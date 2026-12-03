use crate::http::{decode_html_entities, strip_html_tags, FetchOutcome, PoliteHttpClient};
use crate::sources::{RawSighting, SourceBatchResult};
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use monarr_core::Result;
use monarr_db::Database;
use quick_xml::events::Event;
use quick_xml::Reader;
use regex::Regex;

const BLURAY_RSS_URL: &str = "https://www.blu-ray.com/rss/newreleasesfeed.xml";

pub async fn collect(http: &PoliteHttpClient, db: &Database) -> Result<SourceBatchResult> {
    match http
        .get_text("bluray_rss", BLURAY_RSS_URL, Some(db), true)
        .await?
    {
        FetchOutcome::NotModified => Ok(SourceBatchResult {
            source: "bluray_rss".to_string(),
            not_modified: true,
            ..Default::default()
        }),
        FetchOutcome::Fetched {
            body,
            etag,
            last_modified,
        } => {
            let sightings = parse_bluray_rss(&body)?;
            Ok(SourceBatchResult {
                source: "bluray_rss".to_string(),
                sightings,
                etag,
                last_modified,
                http_fetched: true,
                ..Default::default()
            })
        }
    }
}

pub fn parse_bluray_rss(xml: &str) -> Result<Vec<RawSighting>> {
    let mut reader = Reader::from_str(xml);
    reader.config_mut().trim_text(true);

    let mut out = Vec::new();
    let mut buf = Vec::new();
    let mut in_item = false;
    let mut cur_tag = String::new();
    let mut title = String::new();
    let mut link = String::new();
    let mut guid = String::new();
    let mut desc = String::new();
    let mut pub_date = String::new();

    let year_re = Regex::new(r"\b(19\d{2}|20\d{2})\b").expect("valid year regex");

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                if name == "item" {
                    in_item = true;
                    title.clear();
                    link.clear();
                    guid.clear();
                    desc.clear();
                    pub_date.clear();
                } else if in_item {
                    cur_tag = name;
                }
            }
            Ok(Event::Text(e)) if in_item => {
                let txt = decode_html_entities(&String::from_utf8_lossy(e.as_ref()));
                match cur_tag.as_str() {
                    "title" => title.push_str(&txt),
                    "link" => link.push_str(&txt),
                    "guid" => guid.push_str(&txt),
                    "description" => desc.push_str(&txt),
                    "pubDate" => pub_date.push_str(&txt),
                    _ => {}
                }
            }
            Ok(Event::CData(e)) if in_item => {
                let txt = String::from_utf8_lossy(e.as_ref()).into_owned();
                match cur_tag.as_str() {
                    "title" => title.push_str(&txt),
                    "description" => desc.push_str(&txt),
                    _ => {}
                }
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                if name == "item" && in_item {
                    in_item = false;
                    if let Some(sighting) =
                        build_bluray_sighting(&title, &link, &guid, &desc, &pub_date, &year_re)
                    {
                        out.push(sighting);
                    }
                }
                cur_tag.clear();
            }
            Ok(Event::Eof) => break,
            Err(e) => {
                return Err(monarr_core::MonarrError::Parse(format!(
                    "blu-ray RSS XML parse error: {e}"
                )));
            }
            _ => {}
        }
        buf.clear();
    }

    Ok(out)
}

fn build_bluray_sighting(
    raw_title: &str,
    link: &str,
    guid: &str,
    desc_raw: &str,
    pub_date: &str,
    year_re: &Regex,
) -> Option<RawSighting> {
    let raw = decode_html_entities(raw_title.trim());
    if raw.is_empty() {
        return None;
    }

    let is_4k = raw.contains("4K") || raw.to_ascii_lowercase().contains("uhd");
    let milestone = if is_4k {
        "physical_4k"
    } else {
        "physical_bluray"
    };

    let clean_title = raw
        .trim_end_matches("(Blu-ray)")
        .trim()
        .trim_end_matches("4K")
        .trim_end_matches("(4K UHD)")
        .trim_end_matches("3D")
        .trim()
        .to_string();
    if clean_title.is_empty() {
        return None;
    }

    let desc_clean = strip_html_tags(desc_raw);
    let year = year_re
        .captures(&desc_clean)
        .and_then(|c| c[1].parse::<u16>().ok());

    let observed_time_utc = parse_rfc2822_or_desc_date(pub_date, &desc_clean)?;

    let studio = desc_clean
        .split('|')
        .next()
        .map(str::trim)
        .filter(|s| !s.is_empty() && s.len() < 60)
        .map(str::to_string);

    let key = if !guid.trim().is_empty() {
        guid.trim().to_string()
    } else {
        format!("bluray:{clean_title}:{milestone}")
    };

    Some(RawSighting {
        source: "bluray_rss".to_string(),
        source_key: key,
        kind: "movie".to_string(),
        title: clean_title,
        year,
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
        network: studio,
        genre: None,
        poster_url: None,
        backdrop_url: None,
        popularity_users: 0,
        air_schedule: None,
        is_new_series: false,
        source_added_at: None,
        source_url: if link.trim().is_empty() {
            BLURAY_RSS_URL.to_string()
        } else {
            link.trim().to_string()
        },
        excerpt: (!desc_clean.is_empty()).then(|| desc_clean.chars().take(320).collect()),
        ..Default::default()
    })
}

fn parse_rfc2822_or_desc_date(pub_date: &str, desc: &str) -> Option<DateTime<Utc>> {
    if let Ok(dt) = DateTime::parse_from_rfc2822(pub_date.trim()) {
        let nd = dt.date_naive();
        return Some(Utc.from_utc_datetime(&nd.and_hms_opt(0, 0, 0)?));
    }
    // Fallback: look for "Dec 01, 2026" inside desc
    let re =
        Regex::new(r"\b(Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)\s+(\d{1,2}),\s+(\d{4})\b")
            .ok()?;
    let cap = re.captures(desc)?;
    let nd = NaiveDate::parse_from_str(&format!("{} {} {}", &cap[1], &cap[2], &cap[3]), "%b %d %Y")
        .ok()?;
    Some(Utc.from_utc_datetime(&nd.and_hms_opt(0, 0, 0)?))
}
