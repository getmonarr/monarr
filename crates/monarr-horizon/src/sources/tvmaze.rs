use crate::http::{strip_html_tags, FetchOutcome, PoliteHttpClient};
use crate::sources::{RawSighting, SourceBatchResult};
use chrono::{DateTime, Duration, NaiveDate, TimeZone, Utc};
use monarr_core::Result;
use monarr_db::Database;
use serde::Deserialize;

#[derive(Deserialize)]
struct TvMazeEntry {
    name: Option<String>,
    season: Option<i64>,
    number: Option<i64>,
    #[serde(rename = "type")]
    ep_type: Option<String>,
    airstamp: Option<String>,
    airdate: Option<String>,
    summary: Option<String>,
    url: Option<String>,
    show: Option<TvMazeShow>,
    #[serde(rename = "_embedded")]
    embedded: Option<TvMazeEmbedded>,
}

#[derive(Deserialize)]
struct TvMazeEmbedded {
    show: Option<TvMazeShow>,
}

#[derive(Deserialize)]
struct TvMazeRating {
    average: Option<f64>,
}

#[derive(Deserialize)]
struct TvMazeShow {
    id: Option<u64>,
    name: Option<String>,
    #[serde(rename = "type")]
    show_type: Option<String>,
    language: Option<String>,
    status: Option<String>,
    premiered: Option<String>,
    #[serde(default)]
    genres: Vec<String>,
    weight: Option<u64>,
    rating: Option<TvMazeRating>,
    summary: Option<String>,
    url: Option<String>,
    externals: Option<TvMazeExternals>,
    network: Option<TvMazeChannel>,
    #[serde(rename = "webChannel")]
    web_channel: Option<TvMazeChannel>,
    image: Option<TvMazeImage>,
}

#[derive(Deserialize)]
struct TvMazeExternals {
    imdb: Option<String>,
    thetvdb: Option<u64>,
}

#[derive(Deserialize)]
struct TvMazeChannel {
    name: Option<String>,
}

#[derive(Deserialize)]
struct TvMazeImage {
    medium: Option<String>,
    original: Option<String>,
}

fn truncate_excerpt(s: String, max_chars: usize) -> Option<String> {
    let trimmed = s.trim();
    if trimmed.is_empty() {
        return None;
    }
    if trimmed.chars().count() <= max_chars {
        return Some(trimmed.to_string());
    }
    let truncated: String = trimmed.chars().take(max_chars).collect();
    Some(truncated)
}

pub async fn collect(
    http: &PoliteHttpClient,
    db: &Database,
    countries: &[String],
    lookahead_days: u16,
) -> Result<SourceBatchResult> {
    collect_days(countries, lookahead_days, |url| async move {
        let fetched = http.get_text("tvmaze", &url, Some(db), false).await;
        // After repeated failures the source is paused, so the remaining days would fail too.
        let paused = http.breaker_for("tvmaze").check_ready().is_err();
        (fetched, paused)
    })
    .await
}

/// Collect day by day. `fetch` also says whether to stop asking after this answer.
async fn collect_days<F, Fut>(
    countries: &[String],
    lookahead_days: u16,
    fetch: F,
) -> Result<SourceBatchResult>
where
    F: Fn(String) -> Fut,
    Fut: std::future::Future<Output = (Result<FetchOutcome>, bool)>,
{
    let days = lookahead_days.clamp(1, 30) as i64;
    let today = Utc::now().date_naive();
    let mut sightings = Vec::new();
    let mut any_fetched = false;
    let mut last_err = None;

    'days: for offset in 0..days {
        let date = (today + Duration::days(offset)).format("%Y-%m-%d");
        let mut pages: Vec<(String, bool)> = countries
            .iter()
            .map(|country| {
                let url = format!("https://api.tvmaze.com/schedule?country={country}&date={date}");
                (url, false)
            })
            .collect();
        pages.push((
            format!("https://api.tvmaze.com/schedule/web?date={date}"),
            true,
        ));
        for (url, is_web) in pages {
            let (fetched, stop) = fetch(url).await;
            let found = match fetched {
                Ok(FetchOutcome::Fetched { body, .. }) => parse_tvmaze_schedule(&body, is_web),
                Ok(FetchOutcome::NotModified) => continue,
                Err(e) => Err(e),
            };
            match found {
                Ok(found) => {
                    any_fetched = true;
                    sightings.extend(found);
                }
                // One bad answer does not cost the other days.
                Err(e) => {
                    tracing::warn!(source = "tvmaze", %date, error = %e, "schedule fetch failed");
                    last_err = Some(e);
                }
            }
            if stop {
                break 'days;
            }
        }
    }

    if let (false, Some(err)) = (any_fetched, last_err) {
        return Err(err);
    }
    Ok(SourceBatchResult {
        source: "tvmaze".to_string(),
        sightings,
        http_fetched: any_fetched,
        ..Default::default()
    })
}

pub fn parse_tvmaze_schedule(json_str: &str, is_web: bool) -> Result<Vec<RawSighting>> {
    let arr: Vec<TvMazeEntry> = serde_json::from_str(json_str)
        .map_err(|e| monarr_core::MonarrError::Parse(format!("tvmaze JSON parse error: {e}")))?;
    let mut out = Vec::with_capacity(arr.len());

    for item in arr {
        let show = item.show.or_else(|| item.embedded.and_then(|e| e.show));
        let Some(show) = show else {
            continue;
        };

        let Some(title) = show
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };

        let show_type = show.show_type.as_deref().unwrap_or("");
        if matches!(show_type, "News" | "Sports" | "Talk Show") && is_web {
            continue;
        }

        let season = item.season.map(|v| v as i32);
        let episode = item.number.map(|v| v as i32);
        if season.is_none() || episode.is_none() {
            continue;
        }

        let (observed_time_utc, has_exact_time, air_schedule) = if let Some(dt) = item
            .airstamp
            .as_deref()
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        {
            let utc_dt = dt.with_timezone(&Utc);
            // Preserve local broadcast calendar date/offset when the RFC 3339 airstamp
            // crosses midnight into a different UTC date.
            let schedule = (dt.date_naive() != utc_dt.date_naive())
                .then(|| format!("{} ({})", dt.format("%Y-%m-%d %H:%M"), dt.offset()));
            (utc_dt, true, schedule)
        } else if let Some(airdate) = item.airdate.as_deref() {
            if let Ok(nd) = NaiveDate::parse_from_str(airdate, "%Y-%m-%d") {
                (
                    Utc.from_utc_datetime(&nd.and_hms_opt(0, 0, 0).expect("valid time")),
                    false,
                    None,
                )
            } else {
                continue;
            }
        } else {
            continue;
        };

        let tvmaze_id = show.id;
        let imdb_id = show
            .externals
            .as_ref()
            .and_then(|e| e.imdb.as_deref())
            .filter(|s| s.starts_with("tt"))
            .map(str::to_string);
        let tvdb_id = show.externals.as_ref().and_then(|e| e.thetvdb);

        let year = show
            .premiered
            .as_deref()
            .and_then(|p| p.get(0..4))
            .and_then(|y| y.parse::<u16>().ok());

        let network = show
            .network
            .as_ref()
            .and_then(|n| n.name.as_deref())
            .or_else(|| show.web_channel.as_ref().and_then(|n| n.name.as_deref()))
            .map(str::to_string);

        let genre = if show.genres.is_empty() {
            None
        } else {
            Some(show.genres.join(", "))
        };

        let poster_url = show
            .image
            .as_ref()
            .and_then(|i| i.medium.as_deref().or(i.original.as_deref()))
            .map(str::to_string);

        let backdrop_url = show
            .image
            .as_ref()
            .and_then(|i| i.original.as_deref())
            .map(str::to_string);

        let tvmaze_weight = show.weight.map(|w| w.min(100) as u32);
        let rating = show.rating.and_then(|r| r.average).filter(|&v| v > 0.0);
        let show_type_opt = show
            .show_type
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let language = show
            .language
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let series_status = show
            .status
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let is_streaming = show.web_channel.is_some() && show.network.is_none();

        let episode_title = item
            .name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

        let excerpt = item
            .summary
            .as_deref()
            .or(show.summary.as_deref())
            .map(strip_html_tags)
            .and_then(|s| truncate_excerpt(s, 400));

        let source_url = item
            .url
            .as_deref()
            .or(show.url.as_deref())
            .unwrap_or("https://www.tvmaze.com")
            .to_string();

        let source_key = format!(
            "tvmaze:{}",
            tvmaze_id
                .map(|id| id.to_string())
                .unwrap_or_else(|| title.to_ascii_lowercase())
        );

        let s_num = season.unwrap_or(0);
        let e_num = episode.unwrap_or(0);
        let mut episode_flags = Vec::new();
        let ep_type_l = item.ep_type.as_deref().unwrap_or("").to_ascii_lowercase();
        if s_num == 0 || ep_type_l.contains("special") {
            episode_flags.push("special".to_string());
        }
        let ep_title_l = episode_title.as_deref().unwrap_or("").to_ascii_lowercase();
        if ep_type_l.contains("finale")
            || ep_title_l.contains("season finale")
            || ep_title_l.contains("series finale")
        {
            episode_flags.push("finale".to_string());
        }
        if show_type_opt
            .as_deref()
            .is_some_and(|st| st.eq_ignore_ascii_case("Mini-Series"))
        {
            episode_flags.push("limited".to_string());
        }
        let premiere_kind = if s_num == 1 && e_num == 1 {
            Some("new_series".to_string())
        } else if s_num > 1 && e_num == 1 {
            Some("returning_season".to_string())
        } else {
            Some("episode".to_string())
        };

        out.push(RawSighting {
            source: "tvmaze".to_string(),
            source_key,
            kind: "tv".to_string(),
            title: title.to_string(),
            year,
            imdb_id,
            tmdb_id: None,
            tvdb_id,
            tvmaze_id,
            milestone: "episode_air".to_string(),
            premiere_kind,
            season,
            episode,
            episode_title,
            observed_time_utc: Some(observed_time_utc),
            has_exact_time,
            network,
            genre,
            poster_url,
            backdrop_url,
            popularity_users: 0,
            tvmaze_weight,
            rating,
            show_type: show_type_opt,
            language,
            series_status,
            is_streaming,
            episode_flags,
            air_schedule,
            is_new_series: s_num == 1 && e_num == 1,
            source_added_at: None,
            source_url,
            excerpt,
            ..Default::default()
        });
    }

    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use monarr_core::MonarrError;
    use std::cell::Cell;

    #[tokio::test]
    async fn one_failed_day_does_not_cost_the_others() {
        let page = r#"[{"season":1,"number":2,"airdate":"2027-01-02","show":{"name":"Show"}}]"#;
        // Answers in order; the last flag pauses the source.
        let run = |answers: &'static [(bool, bool)]| async move {
            let asked = Cell::new(0);
            let res = collect_days(&["US".to_string()], 2, |_| {
                let (ok, stop) = answers[asked.replace(asked.get() + 1)];
                let answer = if ok {
                    Ok(FetchOutcome::Fetched {
                        body: page.to_string(),
                        etag: None,
                        last_modified: None,
                    })
                } else {
                    Err(MonarrError::Network("HTTP 503".into()))
                };
                std::future::ready((answer, stop))
            })
            .await;
            (res.map(|b| b.sightings.len()), asked.get())
        };
        let (found, asked) =
            run(&[(true, false), (false, false), (true, false), (true, false)]).await;
        assert_eq!((found.unwrap(), asked), (3, 4));
        let (found, asked) = run(&[(true, false), (false, true)]).await;
        assert_eq!((found.unwrap(), asked), (1, 2));
        let (found, asked) = run(&[(false, true)]).await;
        assert!(found.is_err());
        assert_eq!(asked, 1);
    }
}
