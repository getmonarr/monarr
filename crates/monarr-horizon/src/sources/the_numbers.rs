use crate::http::{decode_html_entities, strip_html_tags, FetchOutcome, PoliteHttpClient};
use crate::sources::{RawSighting, SourceBatchResult};
use chrono::{Datelike, NaiveDate, TimeZone, Utc};
use monarr_core::Result;
use monarr_db::Database;
use regex::Regex;
use std::sync::OnceLock;

const THE_NUMBERS_URL: &str = "https://www.the-numbers.com/movies/release-schedule";

pub async fn collect(http: &PoliteHttpClient, db: &Database) -> Result<SourceBatchResult> {
    match http
        .get_text("the_numbers", THE_NUMBERS_URL, Some(db), true)
        .await?
    {
        FetchOutcome::NotModified => Ok(SourceBatchResult {
            source: "the_numbers".to_string(),
            not_modified: true,
            ..Default::default()
        }),
        FetchOutcome::Fetched {
            body,
            etag,
            last_modified,
        } => {
            let sightings = parse_the_numbers_schedule(&body);
            Ok(SourceBatchResult {
                source: "the_numbers".to_string(),
                sightings,
                etag,
                last_modified,
                http_fetched: true,
                ..Default::default()
            })
        }
    }
}

pub fn parse_the_numbers_schedule(html: &str) -> Vec<RawSighting> {
    static TR_RE: OnceLock<Regex> = OnceLock::new();
    static ID_DATE_RE: OnceLock<Regex> = OnceLock::new();
    static MOVIE_RE: OnceLock<Regex> = OnceLock::new();

    let tr_re =
        TR_RE.get_or_init(|| Regex::new(r#"(?s)<tr([^>]*)>(.*?)</tr>"#).expect("valid tr regex"));
    let id_date_re = ID_DATE_RE.get_or_init(|| {
        Regex::new(r#"id=["'](\d{4}-\d{2}-\d{2})["']"#).expect("valid date id regex")
    });
    let movie_re = MOVIE_RE.get_or_init(|| {
        Regex::new(
            r#"(?s)<b><a href="(/movie/[^"]+)">([^<]+)</a></b>\s*([^<]*)</td>\s*<td>(.*?)</td>"#,
        )
        .expect("valid movie row regex")
    });

    let mut out = Vec::new();
    let mut current_date: Option<NaiveDate> = None;

    for tr in tr_re.captures_iter(html) {
        let attrs = &tr[1];
        let body = &tr[2];

        if let Some(dcap) = id_date_re.captures(attrs) {
            if let Ok(nd) = NaiveDate::parse_from_str(&dcap[1], "%Y-%m-%d") {
                current_date = Some(nd);
            }
        }

        let Some(rel_date) = current_date else {
            continue;
        };

        let Some(mcap) = movie_re.captures(body) else {
            continue;
        };

        let rel_href = mcap[1].trim();
        let title = decode_html_entities(mcap[2].trim());
        if title.is_empty() {
            continue;
        }
        let release_note = decode_html_entities(mcap[3].trim());
        let distributor = strip_html_tags(&mcap[4]);

        let milestone = classify_the_numbers_distributor(&distributor, &release_note);

        let observed_time_utc =
            Utc.from_utc_datetime(&rel_date.and_hms_opt(0, 0, 0).expect("valid midnight"));

        out.push(RawSighting {
            source: "the_numbers".to_string(),
            source_key: format!("thenumbers:{rel_href}"),
            kind: "movie".to_string(),
            title,
            year: Some(rel_date.year() as u16),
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
            source_url: format!("https://www.the-numbers.com{rel_href}"),
            excerpt: (!release_note.is_empty()).then_some(release_note),
            ..Default::default()
        });
    }

    out
}

pub(crate) fn classify_the_numbers_distributor(
    distributor: &str,
    release_note: &str,
) -> &'static str {
    let dist_only_lower = distributor.to_ascii_lowercase();
    let combined_lower = format!("{distributor} {release_note}").to_ascii_lowercase();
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
        "streaming",
        "digital",
    ]
    .iter()
    .any(|kw| combined_lower.contains(kw))
        || dist_only_lower
            .split(|c: char| !c.is_alphanumeric())
            .any(|tok| tok == "max");
    if is_streaming {
        "streaming"
    } else {
        "theatrical"
    }
}
