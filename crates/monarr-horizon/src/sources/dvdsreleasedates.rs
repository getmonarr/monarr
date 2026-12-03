use crate::http::{decode_html_entities, FetchOutcome, PoliteHttpClient};
use crate::sources::{RawSighting, SourceBatchResult};
use chrono::{Datelike, NaiveDate, TimeZone, Utc};
use monarr_core::Result;
use monarr_db::Database;
use regex::Regex;

pub async fn collect(http: &PoliteHttpClient, db: &Database) -> Result<SourceBatchResult> {
    let year = Utc::now().year();
    let pages = [
        (
            "digital",
            "https://www.dvdsreleasedates.com/digital-releases/".to_string(),
        ),
        (
            "physical_bluray",
            "https://www.dvdsreleasedates.com/".to_string(),
        ),
        (
            "physical_4k",
            "https://www.dvdsreleasedates.com/4k-uhd-blu-rays/".to_string(),
        ),
        (
            "theatrical",
            format!("https://www.dvdsreleasedates.com/new-movies-{year}/"),
        ),
    ];

    let mut sightings = Vec::new();
    let mut any_fetched = false;
    let mut next_digital_url: Option<String> = None;

    for (milestone, url) in pages {
        match http
            .get_text("dvdsreleasedates", &url, Some(db), false)
            .await
        {
            Ok(FetchOutcome::Fetched { body, .. }) => {
                any_fetched = true;
                sightings.extend(parse_dvdsreleasedates_page(&body, milestone, &url));
                if milestone == "digital" {
                    next_digital_url = extract_next_month_link(&body);
                }
            }
            Ok(FetchOutcome::NotModified) => {}
            Err(e) => {
                tracing::warn!(source = "dvdsreleasedates", milestone, error = %e, "page fetch failed");
            }
        }
    }

    if let Some(next_url) = next_digital_url {
        if let Ok(FetchOutcome::Fetched { body, .. }) = http
            .get_text("dvdsreleasedates", &next_url, Some(db), false)
            .await
        {
            any_fetched = true;
            sightings.extend(parse_dvdsreleasedates_page(&body, "digital", &next_url));
        }
    }

    Ok(SourceBatchResult {
        source: "dvdsreleasedates".to_string(),
        sightings,
        http_fetched: any_fetched,
        ..Default::default()
    })
}

fn extract_next_month_link(html: &str) -> Option<String> {
    // e.g. <a class='monthlink' href='/digital-releases/2027/1/digital-hd-releases-january-2027' >Jan 2027 &gt;</a>
    let re =
        Regex::new(r#"<a[^>]*class=['"]monthlink['"][^>]*href=['"]([^'"]+)['"][^>]*>[^<]*&gt;"#)
            .ok()?;
    let cap = re.captures(html)?;
    let href = cap[1].trim();
    if href.starts_with("http") {
        Some(href.to_string())
    } else {
        Some(format!("https://www.dvdsreleasedates.com{href}"))
    }
}

pub fn parse_dvdsreleasedates_page(
    html: &str,
    milestone: &str,
    base_url: &str,
) -> Vec<RawSighting> {
    let date_re =
        Regex::new(r#"(?s)<td[^>]*class=['"]reldate[^'"]*['"][^>]*>(?:<a[^>]*></a>)?\s*([^<]+)"#)
            .expect("valid reldate regex");
    let cell_re =
        Regex::new(r#"(?s)<td class=['"]dvdcell['"]>(.*?)</td>\s*</tr>\s*</table>\s*</td>"#)
            .expect("valid dvdcell regex");
    let link_title_re =
        Regex::new(r#"<a[^>]*href=['"](/movies/(\d+)/[^'"]+)['"][^>]*>([^<]+)</a>"#)
            .expect("valid link title regex");
    let poster_re = Regex::new(r#"<img[^>]*src=['"]([^'"]+)['"]"#).expect("valid poster regex");
    let imdb_re = Regex::new(r#"imdb\.com/title/(tt\d+)"#).expect("valid imdb regex");
    let rating_re =
        Regex::new(r#"<td class=['"]imdblink right['"]>([^<&]+)"#).expect("valid mpaa regex");

    let mut date_spans: Vec<(usize, NaiveDate)> = Vec::new();
    for m in date_re.captures_iter(html) {
        if let Some(full) = m.get(0) {
            if let Some(nd) = parse_human_date(&decode_html_entities(&m[1])) {
                date_spans.push((full.start(), nd));
            }
        }
    }

    if date_spans.is_empty() {
        return Vec::new();
    }

    let mut out = Vec::new();
    for cell in cell_re.captures_iter(html) {
        let Some(full) = cell.get(0) else { continue };
        let pos = full.start();
        let Some((_, rel_date)) = date_spans.iter().rev().find(|(dpos, _)| *dpos <= pos) else {
            continue;
        };

        let chunk = &cell[1];
        let mut movie_path = None;
        let mut movie_id = None;
        let mut title = None;
        for cap in link_title_re.captures_iter(chunk) {
            movie_path = Some(cap[1].to_string());
            movie_id = Some(cap[2].to_string());
            let t = decode_html_entities(cap[3].trim());
            if !t.is_empty() {
                title = Some(t);
            }
        }
        let (Some(title), Some(movie_id), Some(movie_path)) = (title, movie_id, movie_path) else {
            continue;
        };

        let imdb_id = imdb_re.captures(chunk).map(|c| c[1].to_string());
        let poster_url = poster_re.captures(chunk).map(|c| {
            let src = c[1].trim();
            if src.starts_with("http") {
                src.to_string()
            } else {
                format!("https://www.dvdsreleasedates.com{src}")
            }
        });
        let mpaa = rating_re
            .captures(chunk)
            .map(|c| decode_html_entities(c[1].trim()))
            .filter(|s| !s.is_empty());

        let observed_time_utc =
            Utc.from_utc_datetime(&rel_date.and_hms_opt(0, 0, 0).expect("valid midnight"));

        out.push(RawSighting {
            source: "dvdsreleasedates".to_string(),
            source_key: format!("dvds:{movie_id}"),
            kind: "movie".to_string(),
            title,
            year: Some(rel_date.year() as u16),
            imdb_id,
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
            network: None,
            genre: None,
            poster_url,
            backdrop_url: None,
            popularity_users: 0,
            air_schedule: None,
            is_new_series: false,
            source_added_at: None,
            source_url: format!("https://www.dvdsreleasedates.com{movie_path}"),
            excerpt: mpaa.map(|r| format!("Rated {r} (via {base_url})")),
            ..Default::default()
        });
    }

    out
}

fn parse_human_date(raw: &str) -> Option<NaiveDate> {
    let cleaned = raw.trim().trim_start_matches("Week of ").replace(',', "");
    let parts: Vec<&str> = cleaned.split_whitespace().collect();
    if parts.len() < 3 {
        return None;
    }
    let tail = &parts[parts.len() - 3..];
    let month = match tail[0].to_ascii_lowercase().as_str() {
        "january" | "jan" => 1,
        "february" | "feb" => 2,
        "march" | "mar" => 3,
        "april" | "apr" => 4,
        "may" => 5,
        "june" | "jun" => 6,
        "july" | "jul" => 7,
        "august" | "aug" => 8,
        "september" | "sep" | "sept" => 9,
        "october" | "oct" => 10,
        "november" | "nov" => 11,
        "december" | "dec" => 12,
        _ => return None,
    };
    let day: u32 = tail[1].parse().ok()?;
    let year: i32 = tail[2].parse().ok()?;
    NaiveDate::from_ymd_opt(year, month, day)
}
