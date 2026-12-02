use crate::http::{strip_html_tags, FetchOutcome, PoliteHttpClient};
use crate::sources::{RawSighting, SourceBatchResult};
use chrono::{DateTime, Duration, NaiveDate, TimeZone, Utc};
use monarr_core::Result;
use monarr_db::Database;
use serde_json::Value;

pub async fn collect(
    http: &PoliteHttpClient,
    db: &Database,
    countries: &[String],
    lookahead_days: u16,
) -> Result<SourceBatchResult> {
    let days = lookahead_days.clamp(1, 30) as i64;
    let today = Utc::now().date_naive();
    let mut sightings = Vec::new();
    let mut any_fetched = false;

    for offset in 0..days {
        let d = today + Duration::days(offset);
        let date_str = d.format("%Y-%m-%d").to_string();

        for country in countries {
            let url = format!("https://api.tvmaze.com/schedule?country={country}&date={date_str}");
            if let FetchOutcome::Fetched { body, .. } =
                http.get_text("tvmaze", &url, Some(db), false).await?
            {
                any_fetched = true;
                sightings.extend(parse_tvmaze_schedule(&body, false)?);
            }
        }

        let web_url = format!("https://api.tvmaze.com/schedule/web?date={date_str}");
        if let FetchOutcome::Fetched { body, .. } =
            http.get_text("tvmaze", &web_url, Some(db), false).await?
        {
            any_fetched = true;
            sightings.extend(parse_tvmaze_schedule(&body, true)?);
        }
    }

    Ok(SourceBatchResult {
        source: "tvmaze".to_string(),
        sightings,
        http_fetched: any_fetched,
        ..Default::default()
    })
}

pub fn parse_tvmaze_schedule(json_str: &str, is_web: bool) -> Result<Vec<RawSighting>> {
    let arr: Vec<Value> = serde_json::from_str(json_str)
        .map_err(|e| monarr_core::MonarrError::Parse(format!("tvmaze JSON parse error: {e}")))?;
    let mut out = Vec::with_capacity(arr.len());

    for item in arr {
        let show = item
            .get("show")
            .or_else(|| item.get("_embedded").and_then(|e| e.get("show")));
        let Some(show) = show else {
            continue;
        };

        let Some(title) = show.get("name").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        if title.is_empty() {
            continue;
        }

        let show_type = show.get("type").and_then(Value::as_str).unwrap_or("");
        if matches!(show_type, "News" | "Sports" | "Talk Show") && is_web {
            continue;
        }

        let season = item.get("season").and_then(Value::as_i64).map(|v| v as i32);
        let episode = item.get("number").and_then(Value::as_i64).map(|v| v as i32);
        if season.is_none() || episode.is_none() {
            continue;
        }

        let (observed_time_utc, has_exact_time) =
            if let Some(airstamp) = item.get("airstamp").and_then(Value::as_str) {
                if let Ok(dt) = DateTime::parse_from_rfc3339(airstamp) {
                    (dt.with_timezone(&Utc), true)
                } else {
                    continue;
                }
            } else if let Some(airdate) = item.get("airdate").and_then(Value::as_str) {
                if let Ok(nd) = NaiveDate::parse_from_str(airdate, "%Y-%m-%d") {
                    (
                        Utc.from_utc_datetime(&nd.and_hms_opt(0, 0, 0).expect("valid time")),
                        false,
                    )
                } else {
                    continue;
                }
            } else {
                continue;
            };

        let tvmaze_id = show.get("id").and_then(Value::as_u64);
        let externals = show.get("externals");
        let imdb_id = externals
            .and_then(|e| e.get("imdb"))
            .and_then(Value::as_str)
            .filter(|s| s.starts_with("tt"))
            .map(str::to_string);
        let tvdb_id = externals
            .and_then(|e| e.get("thetvdb"))
            .and_then(Value::as_u64);

        let year = show
            .get("premiered")
            .and_then(Value::as_str)
            .and_then(|p| p.get(0..4))
            .and_then(|y| y.parse::<u16>().ok());

        let network = show
            .get("network")
            .and_then(|n| n.get("name"))
            .and_then(Value::as_str)
            .or_else(|| {
                show.get("webChannel")
                    .and_then(|n| n.get("name"))
                    .and_then(Value::as_str)
            })
            .map(str::to_string);

        let genre = show
            .get("genres")
            .and_then(Value::as_array)
            .map(|gs| {
                gs.iter()
                    .filter_map(Value::as_str)
                    .collect::<Vec<_>>()
                    .join(", ")
            })
            .filter(|s| !s.is_empty());

        let poster_url = show
            .get("image")
            .and_then(|i| i.get("medium").or_else(|| i.get("original")))
            .and_then(Value::as_str)
            .map(str::to_string);

        let backdrop_url = show
            .get("image")
            .and_then(|i| i.get("original"))
            .and_then(Value::as_str)
            .map(str::to_string);

        let popularity_users = show.get("weight").and_then(Value::as_u64).unwrap_or(0) as u32;

        let episode_title = item
            .get("name")
            .and_then(Value::as_str)
            .map(|s| s.trim().to_string())
            .filter(|s| !s.is_empty());

        let excerpt = item
            .get("summary")
            .and_then(Value::as_str)
            .or_else(|| show.get("summary").and_then(Value::as_str))
            .map(strip_html_tags)
            .filter(|s| !s.is_empty());

        let source_url = item
            .get("url")
            .and_then(Value::as_str)
            .or_else(|| show.get("url").and_then(Value::as_str))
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
            popularity_users,
            air_schedule: None,
            is_new_series: s_num == 1 && e_num == 1,
            source_added_at: None,
            source_url,
            excerpt,
        });
    }

    Ok(out)
}
