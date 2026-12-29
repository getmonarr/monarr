use crate::http::{decode_html_entities, strip_html_tags, FetchOutcome, PoliteHttpClient};
use crate::sources::{RawSighting, SourceBatchResult};
use chrono::{DateTime, NaiveDate, TimeZone, Utc};
use monarr_core::Result;
use monarr_db::Database;
use quick_xml::events::{BytesStart, Event};
use quick_xml::{Reader, XmlVersion};
use regex::Regex;
use std::sync::OnceLock;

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

fn sanitize_rss_poster(raw: &str) -> Option<String> {
    let t = raw.trim();
    if t.is_empty() || t.chars().any(char::is_control) {
        return None;
    }
    let lower = t.to_ascii_lowercase();
    if lower.starts_with("https://") || lower.starts_with("http://") {
        Some(t.to_string())
    } else if t.starts_with('/') && !t.starts_with("//") {
        Some(format!("https://www.blu-ray.com{t}"))
    } else {
        None
    }
}

fn extract_media_poster(e: &BytesStart<'_>, tag_name: &str) -> Option<String> {
    let local = tag_name
        .rsplit(':')
        .next()
        .unwrap_or(tag_name)
        .to_ascii_lowercase();
    let is_media_thumb = tag_name.eq_ignore_ascii_case("media:thumbnail") || local == "thumbnail";
    let is_media_content = tag_name.eq_ignore_ascii_case("media:content");
    let is_enclosure = local == "enclosure";
    if !is_media_thumb && !is_media_content && !is_enclosure {
        return None;
    }

    let mut url: Option<String> = None;
    let mut mime: Option<String> = None;
    let mut medium: Option<String> = None;
    for attr in e.attributes().flatten() {
        let k = String::from_utf8_lossy(attr.key.as_ref()).to_ascii_lowercase();
        let v = attr
            .normalized_value(XmlVersion::Implicit1_0)
            .map(|s| s.into_owned())
            .unwrap_or_else(|_| String::from_utf8_lossy(attr.value.as_ref()).into_owned());
        match k.as_str() {
            "url" => url = Some(v),
            "type" => mime = Some(v),
            "medium" => medium = Some(v),
            _ => {}
        }
    }
    let candidate = url.as_deref().and_then(sanitize_rss_poster)?;
    if is_media_thumb {
        return Some(candidate);
    }
    let mime_is_img = mime
        .as_deref()
        .is_some_and(|m| m.trim().to_ascii_lowercase().starts_with("image/"));
    let medium_is_img = medium
        .as_deref()
        .is_some_and(|m| m.trim().eq_ignore_ascii_case("image"));
    let ext_is_img = {
        let lower = candidate.to_ascii_lowercase();
        let path = lower.split('?').next().unwrap_or(&lower);
        [".jpg", ".jpeg", ".png", ".webp", ".avif"]
            .iter()
            .any(|ext| path.ends_with(ext))
    };
    if mime_is_img || medium_is_img || (is_enclosure && (mime.is_none() || ext_is_img)) {
        Some(candidate)
    } else {
        None
    }
}

pub fn parse_bluray_rss(xml: &str) -> Result<Vec<RawSighting>> {
    let mut reader = Reader::from_str(xml);

    let mut out = Vec::new();
    let mut buf = Vec::new();
    let mut in_item = false;
    let mut cur_tag = String::new();
    let mut title = String::new();
    let mut link = String::new();
    let mut guid = String::new();
    let mut desc = String::new();
    let mut pub_date = String::new();
    let mut item_poster: Option<String> = None;

    static YEAR_RE: OnceLock<Regex> = OnceLock::new();
    static PAREN_YEAR_RE: OnceLock<Regex> = OnceLock::new();
    static IMG_RE: OnceLock<Regex> = OnceLock::new();

    let year_re = YEAR_RE.get_or_init(|| {
        Regex::new(r"(?:\((19\d{2}|20\d{2})\)|\b(19\d{2}|20\d{2})\b)\s*$")
            .expect("valid year regex")
    });
    let paren_year_re = PAREN_YEAR_RE
        .get_or_init(|| Regex::new(r"\((19\d{2}|20\d{2})\)").expect("valid paren year regex"));
    let img_re = IMG_RE.get_or_init(|| {
        Regex::new(r#"(?i)<img\b[^>]*\bsrc=['"]([^'"]+)['"]"#).expect("valid img regex")
    });

    let append_field = |tag: &str,
                        txt: &str,
                        title: &mut String,
                        link: &mut String,
                        guid: &mut String,
                        desc: &mut String,
                        pub_date: &mut String| {
        match tag {
            "title" => title.push_str(txt),
            "link" => link.push_str(txt),
            "guid" => guid.push_str(txt),
            "description" => desc.push_str(txt),
            "pubDate" => pub_date.push_str(txt),
            _ => {}
        }
    };

    loop {
        match reader.read_event_into(&mut buf) {
            Ok(Event::Start(ref e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                if name == "item" {
                    in_item = true;
                    title.clear();
                    link.clear();
                    guid.clear();
                    desc.clear();
                    pub_date.clear();
                    item_poster = None;
                } else if in_item {
                    if item_poster.is_none() {
                        item_poster = extract_media_poster(e, &name);
                    }
                    cur_tag = name;
                }
            }
            Ok(Event::Empty(ref e)) if in_item => {
                let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                if item_poster.is_none() {
                    item_poster = extract_media_poster(e, &name);
                }
            }
            Ok(Event::Text(e)) if in_item => {
                let txt = String::from_utf8_lossy(e.as_ref());
                append_field(
                    &cur_tag,
                    &txt,
                    &mut title,
                    &mut link,
                    &mut guid,
                    &mut desc,
                    &mut pub_date,
                );
            }
            Ok(Event::GeneralRef(ref e)) if in_item => {
                let resolved = if let Ok(Some(ch)) = e.resolve_char_ref() {
                    ch.to_string()
                } else {
                    let raw = e.decode().unwrap_or_default();
                    quick_xml::escape::resolve_xml_entity(&raw)
                        .map(str::to_string)
                        .unwrap_or_else(|| decode_html_entities(&format!("&{raw};")))
                };
                if !resolved.is_empty() {
                    append_field(
                        &cur_tag,
                        &resolved,
                        &mut title,
                        &mut link,
                        &mut guid,
                        &mut desc,
                        &mut pub_date,
                    );
                }
            }
            Ok(Event::CData(e)) if in_item => {
                let txt = String::from_utf8_lossy(e.as_ref()).into_owned();
                append_field(
                    &cur_tag,
                    &txt,
                    &mut title,
                    &mut link,
                    &mut guid,
                    &mut desc,
                    &mut pub_date,
                );
            }
            Ok(Event::End(e)) => {
                let name = String::from_utf8_lossy(e.name().as_ref()).to_string();
                if name == "item" && in_item {
                    in_item = false;
                    if let Some(sighting) = build_bluray_sighting(
                        &title,
                        &link,
                        &guid,
                        &desc,
                        &pub_date,
                        item_poster.take(),
                        &year_re,
                        &paren_year_re,
                        &img_re,
                    ) {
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

#[allow(clippy::too_many_arguments)]
fn build_bluray_sighting(
    raw_title: &str,
    link: &str,
    guid: &str,
    desc_raw: &str,
    pub_date: &str,
    media_poster: Option<String>,
    year_re: &Regex,
    paren_year_re: &Regex,
    img_re: &Regex,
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

    let desc_html = if desc_raw.contains("&lt;") || desc_raw.contains("&gt;") {
        decode_html_entities(desc_raw)
    } else {
        desc_raw.to_string()
    };
    let poster_url = media_poster.or_else(|| {
        img_re
            .captures(&desc_html)
            .and_then(|c| sanitize_rss_poster(&c[1]))
    });
    let desc_clean = strip_html_tags(&desc_html);
    // Prefer a parenthesized production year in title/description (or a right-anchored year
    // at the end of description) so sequel numbers like "Blade Runner 2049" or
    // "2001: A Space Odyssey" do not collide with the release year.
    let year = paren_year_re
        .captures_iter(&clean_title)
        .last()
        .or_else(|| paren_year_re.captures_iter(&desc_clean).last())
        .or_else(|| year_re.captures(&desc_clean))
        .and_then(|c| c.get(1).or_else(|| c.get(2)))
        .and_then(|m| m.as_str().parse::<u16>().ok());

    let observed_time_utc = parse_rfc2822_or_desc_date(pub_date.trim(), &desc_clean)?;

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
        poster_url,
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
    static RE: OnceLock<Regex> = OnceLock::new();
    let re = RE.get_or_init(|| {
        Regex::new(r"\b(Jan|Feb|Mar|Apr|May|Jun|Jul|Aug|Sep|Oct|Nov|Dec)\s+(\d{1,2}),\s+(\d{4})\b")
            .expect("valid desc date regex")
    });
    let cap = re.captures(desc)?;
    let nd = NaiveDate::parse_from_str(&format!("{} {} {}", &cap[1], &cap[2], &cap[3]), "%b %d %Y")
        .ok()?;
    Some(Utc.from_utc_datetime(&nd.and_hms_opt(0, 0, 0)?))
}
