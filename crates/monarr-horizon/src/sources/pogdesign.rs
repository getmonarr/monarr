use crate::http::{decode_html_entities, FetchOutcome, PoliteHttpClient};
use crate::sources::{RawSighting, SourceBatchResult};
use chrono::{DateTime, Datelike, Duration, NaiveDate, NaiveTime, TimeZone, Utc};
use monarr_core::Result;
use monarr_db::Database;
use regex::Regex;
use std::sync::OnceLock;

const POGDESIGN_NEXT_URL: &str = "https://www.pogdesign.co.uk/cat/next-airing";
const POGDESIGN_RECENT_URL: &str = "https://www.pogdesign.co.uk/cat/recent-additions";

pub async fn collect(http: &PoliteHttpClient, db: &Database) -> Result<SourceBatchResult> {
    let mut sightings = Vec::new();
    let mut any_fetched = false;
    let mut any_not_modified = false;
    let mut last_err: Option<monarr_core::MonarrError> = None;
    let now = Utc::now();

    match http
        .get_text("pogdesign", POGDESIGN_NEXT_URL, Some(db), false)
        .await
    {
        Ok(FetchOutcome::Fetched { body, .. }) => {
            any_fetched = true;
            sightings.extend(parse_pogdesign_next_airing(&body, now)?);
        }
        Ok(FetchOutcome::NotModified) => {
            any_not_modified = true;
        }
        Err(e) => {
            tracing::warn!(source = "pogdesign", page = "next-airing", error = %e, "page fetch failed");
            last_err = Some(e);
        }
    }

    match http
        .get_text("pogdesign", POGDESIGN_RECENT_URL, Some(db), false)
        .await
    {
        Ok(FetchOutcome::Fetched { body, .. }) => {
            any_fetched = true;
            sightings.extend(parse_pogdesign_recent_additions(&body, now));
        }
        Ok(FetchOutcome::NotModified) => {
            any_not_modified = true;
        }
        Err(e) => {
            tracing::warn!(source = "pogdesign", page = "recent-additions", error = %e, "page fetch failed");
            last_err = Some(e);
        }
    }

    // Current month + next 2 months of New & Returning TV Shows
    let mut y = now.year();
    let mut m = now.month();
    for _ in 0..3 {
        let month_name = month_full_name(m);
        let url = format!("https://www.pogdesign.co.uk/cat/TV-shows-starting-{month_name}-{y}");
        match http.get_text("pogdesign", &url, Some(db), false).await {
            Ok(FetchOutcome::Fetched { body, .. }) => {
                any_fetched = true;
                sightings.extend(parse_pogdesign_starting_month(&body, y, m));
            }
            Ok(FetchOutcome::NotModified) => {
                any_not_modified = true;
            }
            Err(e) => {
                tracing::warn!(source = "pogdesign", month = %format!("{y}-{m:02}"), error = %e, "starting-month fetch failed");
                last_err = Some(e);
            }
        }
        if m == 12 {
            y += 1;
            m = 1;
        } else {
            m += 1;
        }
    }

    if !any_fetched && !any_not_modified {
        if let Some(err) = last_err {
            return Err(err);
        }
    }

    Ok(SourceBatchResult {
        source: "pogdesign".to_string(),
        sightings,
        not_modified: !any_fetched && any_not_modified,
        http_fetched: any_fetched,
        ..Default::default()
    })
}

pub fn parse_pogdesign_next_airing(html: &str, now: DateTime<Utc>) -> Result<Vec<RawSighting>> {
    static BLOCK_RE: OnceLock<Regex> = OnceLock::new();
    static TAG_RE: OnceLock<Regex> = OnceLock::new();
    static YEAR_RE: OnceLock<Regex> = OnceLock::new();
    static DAY_RE: OnceLock<Regex> = OnceLock::new();
    static HOUR_RE: OnceLock<Regex> = OnceLock::new();
    static MIN_RE: OnceLock<Regex> = OnceLock::new();

    let block_re = BLOCK_RE.get_or_init(|| {
        Regex::new(
            r#"(?s)<div class="theshowname"><strong><a href="([^"]+)">([^<]+)</a></strong></div>\s*<div><em>s(\d+)e(\d+)</em>\s*<a href="([^"]+)"[^>]*>([^<]*)</a></div>\s*</div>\s*<div class="datdeets[^"]*">\s*<div>(.*?)</div>\s*<div class="unt">(.*?)</div>"#,
        )
        .expect("valid pogdesign regex")
    });
    let tag_re = TAG_RE.get_or_init(|| Regex::new(r"<[^>]+>").expect("valid tag regex"));
    let year_re = YEAR_RE.get_or_init(|| Regex::new(r"\((\d{4})\)\s*$").expect("valid year regex"));
    let day_re = DAY_RE.get_or_init(|| Regex::new(r"(\d+)\s+day").expect("valid day regex"));
    let hour_re = HOUR_RE.get_or_init(|| Regex::new(r"(\d+)\s+hour").expect("valid hour regex"));
    let min_re = MIN_RE.get_or_init(|| Regex::new(r"(\d+)\s+minute").expect("valid min regex"));

    let mut out = Vec::new();
    for caps in block_re.captures_iter(html) {
        let show_href = caps[1].trim();
        let raw_title = decode_html_entities(caps[2].trim());
        let season: i32 = caps[3].parse().unwrap_or(0);
        let episode: i32 = caps[4].parse().unwrap_or(0);
        if season <= 0 || episode <= 0 {
            continue;
        }
        let ep_href = caps[5].trim();
        let ep_title = decode_html_entities(caps[6].trim());
        let date_raw = decode_html_entities(&tag_re.replace_all(&caps[7], ""));
        let unt_raw = decode_html_entities(&caps[8]).to_ascii_lowercase();

        let year = year_re
            .captures(&raw_title)
            .and_then(|c| c[1].parse::<u16>().ok());
        let clean_title = year_re.replace(&raw_title, "").trim().to_string();

        let days = day_re
            .captures(&unt_raw)
            .and_then(|c| c[1].parse::<i64>().ok())
            .unwrap_or(0);
        let hours = hour_re
            .captures(&unt_raw)
            .and_then(|c| c[1].parse::<i64>().ok())
            .unwrap_or(0);
        let mins = min_re
            .captures(&unt_raw)
            .and_then(|c| c[1].parse::<i64>().ok())
            .unwrap_or(0);

        // Page text: a countdown beyond ten years is junk, so use the printed date instead.
        let countdown_mins = days
            .saturating_mul(1440)
            .saturating_add(hours.saturating_mul(60))
            .saturating_add(mins);
        let (observed_time_utc, has_exact_time) = if (1..=5_256_000).contains(&countdown_mins) {
            let dt = now + Duration::minutes(countdown_mins);
            let ts = (dt.timestamp() / 60) * 60;
            (Utc.timestamp_opt(ts, 0).single().unwrap_or(dt), true)
        } else if let Some(nd) = parse_pog_date(&date_raw) {
            (
                Utc.from_utc_datetime(&nd.and_hms_opt(0, 0, 0).expect("valid time")),
                false,
            )
        } else {
            continue;
        };

        let slug = show_href
            .trim_start_matches("/cat/")
            .trim_end_matches("-summary")
            .to_string();

        let source_url = if ep_href.starts_with("http") {
            ep_href.to_string()
        } else {
            format!(
                "https://www.pogdesign.co.uk/cat/{}",
                ep_href.trim_start_matches('/')
            )
        };

        let premiere_kind = if season == 1 && episode == 1 {
            Some("new_series".to_string())
        } else if season > 1 && episode == 1 {
            Some("returning_season".to_string())
        } else {
            Some("episode".to_string())
        };

        out.push(RawSighting {
            source: "pogdesign".to_string(),
            source_key: format!("pogdesign:{slug}"),
            kind: "tv".to_string(),
            title: clean_title,
            year,
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            tvmaze_id: None,
            milestone: "episode_air".to_string(),
            premiere_kind,
            season: Some(season),
            episode: Some(episode),
            episode_title: (!ep_title.is_empty()).then_some(ep_title),
            observed_time_utc: Some(observed_time_utc),
            has_exact_time,
            network: None,
            genre: None,
            poster_url: Some(format!("https://pogd.es/assets/new/thumb/{slug}.avif")),
            backdrop_url: Some(format!("https://pogd.es/assets/sibox/{slug}.jpg")),
            popularity_users: 0,
            air_schedule: None,
            is_new_series: season == 1 && episode == 1,
            source_added_at: None,
            source_url,
            excerpt: None,
            ..Default::default()
        });
    }

    Ok(out)
}

pub fn parse_pogdesign_recent_additions(html: &str, now: DateTime<Utc>) -> Vec<RawSighting> {
    static LINK_RE: OnceLock<Regex> = OnceLock::new();
    static BG_RE: OnceLock<Regex> = OnceLock::new();
    static H2_RE: OnceLock<Regex> = OnceLock::new();
    static NET_GENRE_RE: OnceLock<Regex> = OnceLock::new();
    static SYN_RE: OnceLock<Regex> = OnceLock::new();
    static SCHED_RE: OnceLock<Regex> = OnceLock::new();
    static COMMENT_RE: OnceLock<Regex> = OnceLock::new();
    static TAG_RE: OnceLock<Regex> = OnceLock::new();
    static YEAR_RE: OnceLock<Regex> = OnceLock::new();

    let link_re = LINK_RE.get_or_init(|| {
        Regex::new(r#"(?s)<a\s+href="(/cat/([^"]+)-summary)"[^>]*>(.*?)</a>"#)
            .expect("valid recent link regex")
    });
    let bg_re = BG_RE.get_or_init(|| {
        Regex::new(r#"(?:background-image:\s*url\(([^)]+)\)|data-original="([^"]+)")"#)
            .expect("valid bg regex")
    });
    let h2_re = H2_RE.get_or_init(|| Regex::new(r"(?s)<h2>(.*?)</h2>").expect("valid h2 regex"));
    let net_genre_re = NET_GENRE_RE.get_or_init(|| {
        Regex::new(r"(?s)<span[^>]*>([^<]+//[^<]+)</span>").expect("valid net//genre regex")
    });
    let syn_re = SYN_RE.get_or_init(|| {
        Regex::new(r#"(?s)<span class="shwtxt">(.*?)</span>"#).expect("valid shwtxt regex")
    });
    let sched_re = SCHED_RE.get_or_init(|| {
        Regex::new(r#"(?s)<span class="hil selby">(.*?)</span>"#).expect("valid selby regex")
    });
    let comment_re =
        COMMENT_RE.get_or_init(|| Regex::new(r"<!--.*?-->").expect("valid comment regex"));
    let tag_re = TAG_RE.get_or_init(|| Regex::new(r"<[^>]+>").expect("valid tag regex"));
    let year_re = YEAR_RE.get_or_init(|| Regex::new(r"\((\d{4})\)\s*$").expect("valid year regex"));

    let mut out = Vec::new();
    for (idx, chunk) in html.split("class=\"contbox prembox").skip(1).enumerate() {
        let block = chunk.split("</div>").next().unwrap_or(chunk);
        let Some(lcap) = link_re.captures(block) else {
            continue;
        };
        let href = lcap[1].trim();
        let slug = lcap[2].trim();
        let anchor_full = &lcap[0];
        let anchor_inner = &lcap[3];

        let Some(h2) = h2_re.captures(anchor_inner) else {
            continue;
        };
        let raw_title = decode_html_entities(&tag_re.replace_all(&h2[1], ""))
            .trim()
            .to_string();
        if raw_title.is_empty() {
            continue;
        }
        let year = year_re
            .captures(&raw_title)
            .and_then(|c| c[1].parse::<u16>().ok());
        let clean_title = year_re.replace(&raw_title, "").trim().to_string();

        let backdrop_url = bg_re.captures(anchor_full).and_then(|b| {
            b.get(1)
                .or_else(|| b.get(2))
                .map(|m| m.as_str().trim().trim_matches(['"', '\'']).to_string())
        });

        let (network, genre) = if let Some(ng) = net_genre_re.captures(anchor_inner) {
            let decoded = decode_html_entities(ng[1].trim());
            let mut parts = decoded.splitn(2, "//");
            let net = parts
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            let gen = parts
                .next()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string);
            (net, gen)
        } else {
            (None, None)
        };

        let is_new_series = anchor_inner.contains("NEW!");
        let excerpt = syn_re
            .captures(block)
            .map(|c| {
                decode_html_entities(&tag_re.replace_all(&c[1], ""))
                    .trim()
                    .to_string()
            })
            .filter(|s| !s.is_empty());

        let air_schedule = sched_re
            .captures(block)
            .map(|c| {
                let no_comm = comment_re.replace_all(&c[1], "");
                decode_html_entities(&tag_re.replace_all(&no_comm, ""))
                    .split_whitespace()
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .filter(|s| !s.is_empty());

        out.push(RawSighting {
            source: "pogdesign".to_string(),
            source_key: format!("pogdesign:recent:{slug}"),
            kind: "tv".to_string(),
            title: clean_title,
            year,
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            tvmaze_id: None,
            milestone: "title_addition".to_string(),
            premiere_kind: is_new_series.then(|| "new_series".to_string()),
            season: None,
            episode: None,
            episode_title: None,
            observed_time_utc: None,
            has_exact_time: false,
            network,
            genre,
            poster_url: Some(format!("https://pogd.es/assets/new/thumb/{slug}.avif")),
            backdrop_url,
            popularity_users: 0,
            air_schedule,
            is_new_series,
            // Preserve exact page order (item 0 newest)
            source_added_at: Some(now - Duration::seconds(idx as i64)),
            source_url: format!("https://www.pogdesign.co.uk{href}"),
            excerpt,
            ..Default::default()
        });
    }
    out
}

pub fn parse_pogdesign_starting_month(html: &str, year: i32, month: u32) -> Vec<RawSighting> {
    let split_idx = html.find("Returning TV Shows in");
    let (new_part, ret_part) = match split_idx {
        Some(idx) => (&html[..idx], Some(&html[idx..])),
        None => (html, None),
    };

    let mut out = parse_starting_section(new_part, year, month, true);
    if let Some(rp) = ret_part {
        out.extend(parse_starting_section(rp, year, month, false));
    }
    out
}

fn parse_starting_section(
    section_html: &str,
    year: i32,
    default_month: u32,
    is_new: bool,
) -> Vec<RawSighting> {
    static LINK_RE: OnceLock<Regex> = OnceLock::new();
    static BG_RE: OnceLock<Regex> = OnceLock::new();
    static H2_RE: OnceLock<Regex> = OnceLock::new();
    static STARTZ_RE: OnceLock<Regex> = OnceLock::new();
    static TIME_NET_RE: OnceLock<Regex> = OnceLock::new();
    static SYN_RE: OnceLock<Regex> = OnceLock::new();
    static POP_RE: OnceLock<Regex> = OnceLock::new();
    static TAG_RE: OnceLock<Regex> = OnceLock::new();
    static YEAR_RE: OnceLock<Regex> = OnceLock::new();

    let link_re = LINK_RE.get_or_init(|| {
        Regex::new(r#"(?s)<a\s+href="(/cat/([^"]+)-summary)"[^>]*>(.*?)</a>"#)
            .expect("valid starting link regex")
    });
    let bg_re = BG_RE.get_or_init(|| {
        Regex::new(r#"(?:data-original="([^"]+)"|background-image:\s*url\(([^)]+)\))"#)
            .expect("valid bg regex")
    });
    let h2_re = H2_RE.get_or_init(|| Regex::new(r"(?s)<h2>(.*?)</h2>").expect("valid h2 regex"));
    let startz_re = STARTZ_RE.get_or_init(|| {
        Regex::new(
            r#"(?s)<span class="startz">(?:Starts|Returns)\s+(\d+)(?:st|nd|rd|th)?\s+([A-Za-z]+)\s+<span>([^<]+)</span>"#,
        )
        .expect("valid startz regex")
    });
    let time_net_re = TIME_NET_RE.get_or_init(|| {
        Regex::new(r"(?i)^(\d{1,2}:\d{2}\s*(?:am|pm))\s+on\s+(.+)$").expect("valid time_net regex")
    });
    let syn_re = SYN_RE.get_or_init(|| {
        Regex::new(r#"(?s)<span class="shwtxt">(.*?)</span>"#).expect("valid shwtxt regex")
    });
    let pop_re = POP_RE.get_or_init(|| {
        Regex::new(r"Selected by\s*<strong>(\d+)\s*Users?</strong>")
            .expect("valid popularity regex")
    });
    let tag_re = TAG_RE.get_or_init(|| Regex::new(r"<[^>]+>").expect("valid tag regex"));
    let year_re = YEAR_RE.get_or_init(|| Regex::new(r"\((\d{4})\)\s*$").expect("valid year regex"));

    let mut out = Vec::new();
    for chunk in section_html.split("class=\"contbox prembox").skip(1) {
        let block = chunk.split("</div>").next().unwrap_or(chunk);
        let Some(lcap) = link_re.captures(block) else {
            continue;
        };
        let href = lcap[1].trim();
        let slug = lcap[2].trim();
        let anchor_full = &lcap[0];
        let anchor_inner = &lcap[3];

        let Some(h2) = h2_re.captures(anchor_inner) else {
            continue;
        };
        let raw_title = decode_html_entities(&tag_re.replace_all(&h2[1], ""))
            .trim()
            .to_string();
        if raw_title.is_empty() {
            continue;
        }
        let parsed_year = year_re
            .captures(&raw_title)
            .and_then(|c| c[1].parse::<u16>().ok());
        let clean_title = year_re.replace(&raw_title, "").trim().to_string();

        let backdrop_url = bg_re.captures(anchor_full).and_then(|b| {
            b.get(1)
                .or_else(|| b.get(2))
                .map(|m| m.as_str().trim().trim_matches(['"', '\'']).to_string())
        });

        let Some(scap) = startz_re.captures(anchor_inner) else {
            continue;
        };
        let day: u32 = scap[1].parse().unwrap_or(1);
        let mon = parse_month_name(&scap[2]).unwrap_or(default_month);
        let time_and_net = decode_html_entities(scap[3].trim());

        let (naive_time, has_exact_time, network) =
            if let Some(tcap) = time_net_re.captures(&time_and_net) {
                let nt = parse_12h_time(&tcap[1])
                    .unwrap_or_else(|| NaiveTime::from_hms_opt(0, 0, 0).expect("midnight"));
                let net = tcap[2].trim().to_string();
                (nt, true, (!net.is_empty()).then_some(net))
            } else {
                (
                    NaiveTime::from_hms_opt(0, 0, 0).expect("midnight"),
                    false,
                    None,
                )
            };

        // Pogdesign starting-month pages can reference Jan premieres on a Dec page (and vice versa).
        let event_year = if default_month >= 11 && mon <= 2 {
            year + 1
        } else if default_month <= 2 && mon >= 11 {
            year - 1
        } else {
            year
        };
        let Some(nd) = NaiveDate::from_ymd_opt(event_year, mon, day) else {
            continue;
        };
        // Pogdesign prints local broadcast time without an explicit timezone offset; preserve
        // parsed clock time for display/compat while marking `has_exact_time: false` so
        // timezone-aware sources (TVMaze/TMDB) always win reconciliation.
        let _ = has_exact_time;
        let observed_time_utc = Utc.from_utc_datetime(&nd.and_time(naive_time));

        let excerpt = syn_re
            .captures(block)
            .map(|c| {
                decode_html_entities(&tag_re.replace_all(&c[1], ""))
                    .trim()
                    .to_string()
            })
            .filter(|s| !s.is_empty());

        let popularity_users = pop_re
            .captures(block)
            .and_then(|p| p[1].parse::<u32>().ok())
            .unwrap_or(0);

        let premiere_kind = if is_new {
            "new_series".to_string()
        } else {
            "returning_season".to_string()
        };

        out.push(RawSighting {
            source: "pogdesign".to_string(),
            source_key: format!("pogdesign:premiere:{event_year}-{mon:02}:{slug}"),
            kind: "tv".to_string(),
            title: clean_title,
            year: parsed_year,
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: None,
            tvmaze_id: None,
            milestone: "episode_air".to_string(),
            premiere_kind: Some(premiere_kind),
            season: if is_new { Some(1) } else { None },
            episode: Some(1),
            episode_title: None,
            observed_time_utc: Some(observed_time_utc),
            has_exact_time: false,
            network,
            genre: None,
            poster_url: Some(format!("https://pogd.es/assets/new/thumb/{slug}.avif")),
            backdrop_url,
            popularity_users,
            air_schedule: Some(time_and_net),
            is_new_series: is_new,
            source_added_at: None,
            source_url: format!("https://www.pogdesign.co.uk{href}"),
            excerpt,
            ..Default::default()
        });
    }
    out
}

fn parse_12h_time(raw: &str) -> Option<NaiveTime> {
    let cleaned = raw.trim().to_ascii_lowercase().replace(' ', "");
    if let Ok(t) = NaiveTime::parse_from_str(&cleaned, "%I:%M%P") {
        return Some(t);
    }
    NaiveTime::parse_from_str(&cleaned, "%I%P").ok()
}

fn parse_month_name(raw: &str) -> Option<u32> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "jan" | "january" => Some(1),
        "feb" | "february" => Some(2),
        "mar" | "march" => Some(3),
        "apr" | "april" => Some(4),
        "may" => Some(5),
        "jun" | "june" => Some(6),
        "jul" | "july" => Some(7),
        "aug" | "august" => Some(8),
        "sep" | "sept" | "september" => Some(9),
        "oct" | "october" => Some(10),
        "nov" | "november" => Some(11),
        "dec" | "december" => Some(12),
        _ => None,
    }
}

fn month_full_name(m: u32) -> &'static str {
    match m {
        1 => "January",
        2 => "February",
        3 => "March",
        4 => "April",
        5 => "May",
        6 => "June",
        7 => "July",
        8 => "August",
        9 => "September",
        10 => "October",
        11 => "November",
        12 => "December",
        _ => "January",
    }
}

fn parse_pog_date(raw: &str) -> Option<NaiveDate> {
    let cleaned = raw
        .replace("st ", " ")
        .replace("nd ", " ")
        .replace("rd ", " ")
        .replace("th ", " ")
        .replace('\'', "");
    let parts: Vec<&str> = cleaned.split_whitespace().collect();
    if parts.len() != 3 {
        return None;
    }
    let day: u32 = parts[0].parse().ok()?;
    let month: u32 = parse_month_name(parts[1])?;
    let yy: i32 = parts[2].parse().ok()?;
    let year = if (0..100).contains(&yy) {
        // Explicit 2-digit year pivot: 70..=99 -> 1970..=1999, 00..=69 -> 2000..=2069.
        if yy >= 70 {
            1900 + yy
        } else {
            2000 + yy
        }
    } else {
        yy
    };
    NaiveDate::from_ymd_opt(year, month, day)
}
