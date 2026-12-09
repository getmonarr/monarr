use crate::http::{FetchOutcome, PoliteHttpClient};
use crate::sources::{RawSighting, SourceBatchResult};
use chrono::{NaiveDate, TimeZone, Utc};
use monarr_core::Result;
use monarr_db::Database;
use serde_json::Value;

pub async fn collect_tmdb(
    http: &PoliteHttpClient,
    db: &Database,
    api_key: &str,
) -> Result<SourceBatchResult> {
    let url = format!(
        "https://api.themoviedb.org/3/movie/upcoming?api_key={api_key}&language=en-US&page=1"
    );
    let body = match http.get_text("tmdb", &url, Some(db), false).await? {
        FetchOutcome::Fetched { body, .. } => body,
        FetchOutcome::NotModified => {
            return Ok(SourceBatchResult {
                source: "tmdb".to_string(),
                not_modified: true,
                ..Default::default()
            });
        }
    };

    let list_json: Value = serde_json::from_str(&body)
        .map_err(|e| monarr_core::MonarrError::Parse(format!("tmdb upcoming JSON error: {e}")))?;

    let mut sightings = Vec::new();
    let results = list_json
        .get("results")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();

    for movie in results.into_iter().take(20) {
        let Some(tmdb_id) = movie.get("id").and_then(Value::as_u64) else {
            continue;
        };
        let Some(title) = movie.get("title").and_then(Value::as_str).map(str::trim) else {
            continue;
        };
        let overview = movie
            .get("overview")
            .and_then(Value::as_str)
            .map(str::to_string);
        let poster_url = movie
            .get("poster_path")
            .and_then(Value::as_str)
            .map(|p| format!("https://image.tmdb.org/t/p/w342{p}"));

        // Fetch release_dates + external_ids for this movie
        let detail_url = format!(
            "https://api.themoviedb.org/3/movie/{tmdb_id}?api_key={api_key}&append_to_response=release_dates,external_ids"
        );
        if let Ok(FetchOutcome::Fetched { body: det_body, .. }) =
            http.get_text("tmdb", &detail_url, Some(db), false).await
        {
            if let Ok(det) = serde_json::from_str::<Value>(&det_body) {
                sightings.extend(parse_tmdb_movie_detail(
                    &det,
                    tmdb_id,
                    title,
                    overview.as_deref(),
                    poster_url.as_deref(),
                ));
            }
        }
    }

    // Trending TV shows this week (single lightweight page for Heat Meter & premiere signals)
    let tv_trend_url =
        format!("https://api.themoviedb.org/3/trending/tv/week?api_key={api_key}&language=en-US");
    if let Ok(FetchOutcome::Fetched { body: tv_body, .. }) =
        http.get_text("tmdb", &tv_trend_url, Some(db), false).await
    {
        if let Ok(tv_json) = serde_json::from_str::<Value>(&tv_body) {
            sightings.extend(parse_tmdb_trending_tv(&tv_json));
        }
    }

    Ok(SourceBatchResult {
        source: "tmdb".to_string(),
        sightings,
        http_fetched: true,
        ..Default::default()
    })
}

pub fn parse_tmdb_trending_tv(val: &Value) -> Vec<RawSighting> {
    let mut out = Vec::new();
    let Some(results) = val.get("results").and_then(Value::as_array) else {
        return out;
    };
    for (idx, tv) in results.iter().take(20).enumerate() {
        let Some(tmdb_id) = tv.get("id").and_then(Value::as_u64) else {
            continue;
        };
        let Some(title) = tv
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
        else {
            continue;
        };
        let year = tv
            .get("first_air_date")
            .and_then(Value::as_str)
            .and_then(|d| d.get(0..4))
            .and_then(|y| y.parse::<u16>().ok());
        let poster_url = tv
            .get("poster_path")
            .and_then(Value::as_str)
            .map(|p| format!("https://image.tmdb.org/t/p/w342{p}"));
        let backdrop_url = tv
            .get("backdrop_path")
            .and_then(Value::as_str)
            .map(|p| format!("https://image.tmdb.org/t/p/w780{p}"));
        let tmdb_popularity = tv
            .get("popularity")
            .and_then(Value::as_f64)
            .filter(|&p| p > 0.0);
        let rating = tv
            .get("vote_average")
            .and_then(Value::as_f64)
            .filter(|&v| v > 0.0);
        let language = tv
            .get("original_language")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let overview = tv
            .get("overview")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|s| s.chars().take(320).collect());

        out.push(RawSighting {
            source: "tmdb".to_string(),
            source_key: format!("tmdb:tv:{tmdb_id}"),
            kind: "tv".to_string(),
            title: title.to_string(),
            year,
            tmdb_id: Some(tmdb_id),
            milestone: "title_addition".to_string(),
            poster_url,
            backdrop_url,
            tmdb_popularity,
            tmdb_trending_rank: Some((idx + 1) as u32),
            rating,
            language,
            source_url: format!("https://www.themoviedb.org/tv/{tmdb_id}"),
            excerpt: overview,
            ..Default::default()
        });
    }
    out
}

pub fn parse_tmdb_movie_detail(
    det: &Value,
    tmdb_id: u64,
    title: &str,
    overview: Option<&str>,
    poster_url: Option<&str>,
) -> Vec<RawSighting> {
    let imdb_id = det
        .pointer("/external_ids/imdb_id")
        .and_then(Value::as_str)
        .filter(|s| s.starts_with("tt"))
        .map(str::to_string);
    let genre = det
        .get("genres")
        .and_then(Value::as_array)
        .map(|gs| {
            gs.iter()
                .filter_map(|g| g.get("name").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join(", ")
        })
        .filter(|s| !s.is_empty());
    let backdrop_url = det
        .get("backdrop_path")
        .and_then(Value::as_str)
        .map(|p| format!("https://image.tmdb.org/t/p/w780{p}"));
    let year = det
        .get("release_date")
        .and_then(Value::as_str)
        .and_then(|d| d.get(0..4))
        .and_then(|y| y.parse::<u16>().ok());
    let tmdb_popularity = det
        .get("popularity")
        .and_then(Value::as_f64)
        .filter(|&p| p > 0.0);
    let rating = det
        .get("vote_average")
        .and_then(Value::as_f64)
        .filter(|&v| v > 0.0);
    let language = det
        .get("original_language")
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(str::to_string);

    let mut out = Vec::new();
    let Some(countries) = det
        .pointer("/release_dates/results")
        .and_then(Value::as_array)
    else {
        return out;
    };

    for country in countries {
        let iso = country
            .get("iso_3166_1")
            .and_then(Value::as_str)
            .unwrap_or("");
        if iso != "US" && iso != "GB" {
            continue;
        }
        let Some(rels) = country.get("release_dates").and_then(Value::as_array) else {
            continue;
        };
        for rel in rels {
            let rtype = rel.get("type").and_then(Value::as_u64).unwrap_or(0);
            let milestone = match rtype {
                2 | 3 => "theatrical",
                4 => "digital",
                5 => "physical_bluray",
                _ => continue,
            };
            let Some(date_str) = rel
                .get("release_date")
                .and_then(Value::as_str)
                .and_then(|s| s.get(0..10))
            else {
                continue;
            };
            let Ok(nd) = NaiveDate::parse_from_str(date_str, "%Y-%m-%d") else {
                continue;
            };
            let observed_time_utc =
                Utc.from_utc_datetime(&nd.and_hms_opt(0, 0, 0).expect("valid midnight"));

            out.push(RawSighting {
                source: "tmdb".to_string(),
                source_key: format!("tmdb:{tmdb_id}:{iso}"),
                kind: "movie".to_string(),
                title: title.to_string(),
                year,
                imdb_id: imdb_id.clone(),
                tmdb_id: Some(tmdb_id),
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
                genre: genre.clone(),
                poster_url: poster_url.map(str::to_string),
                backdrop_url: backdrop_url.clone(),
                popularity_users: 0,
                tmdb_popularity,
                rating,
                language: language.clone(),
                air_schedule: None,
                is_new_series: false,
                source_added_at: None,
                source_url: format!("https://www.themoviedb.org/movie/{tmdb_id}"),
                excerpt: overview.map(|s| s.chars().take(320).collect()),
                ..Default::default()
            });
        }
    }

    out
}

pub async fn collect_tvdb(
    http: &PoliteHttpClient,
    db: &Database,
    api_key: &str,
) -> Result<SourceBatchResult> {
    // TVDB v4 login to obtain bearer token, then fetch tracked series next-aired metadata if any exist
    let login_resp = http
        .reqwest_client()
        .post("https://api4.thetvdb.com/v4/login")
        .json(&serde_json::json!({ "apikey": api_key }))
        .send()
        .await
        .map_err(|e| monarr_core::MonarrError::Network(format!("tvdb login failed: {e}")))?;

    if !login_resp.status().is_success() {
        return Err(monarr_core::MonarrError::Network(format!(
            "tvdb login HTTP {}",
            login_resp.status()
        )));
    }
    let login_json: Value = monarr_kernel::http::read_bounded_json(login_resp, 1024 * 1024)
        .await
        .map_err(|e| monarr_core::MonarrError::Network(format!("tvdb login json error: {e}")))?;
    let Some(token) = login_json.pointer("/data/token").and_then(Value::as_str) else {
        return Err(monarr_core::MonarrError::Network(
            "tvdb login response missing token".into(),
        ));
    };

    // Enrich TV catalog items that have tvdb_id configured in monarr_db
    let tv_items = db
        .list_catalog_items(Some(monarr_core::MediaKind::Tv))
        .await?;
    let mut sightings = Vec::new();
    for item in tv_items.into_iter().take(25) {
        let tvdb_id = item
            .metadata_json
            .get("tvdb_id")
            .and_then(Value::as_u64)
            .or_else(|| {
                item.external_id
                    .as_deref()
                    .and_then(|s| s.strip_prefix("tvdb:"))
                    .and_then(|v| v.parse().ok())
            });
        let Some(tvdb_id) = tvdb_id else {
            continue;
        };
        let url = format!("https://api4.thetvdb.com/v4/series/{tvdb_id}/episodes/default?page=0");
        let resp = http
            .reqwest_client()
            .get(&url)
            .bearer_auth(token)
            .send()
            .await;
        let Ok(r) = resp else { continue };
        if !r.status().is_success() {
            continue;
        }
        let Ok(val) = monarr_kernel::http::read_bounded_json::<Value>(r, 4 * 1024 * 1024).await
        else {
            continue;
        };
        let Some(eps) = val.pointer("/data/episodes").and_then(Value::as_array) else {
            continue;
        };
        let today = Utc::now().date_naive();
        for ep in eps {
            let Some(aired) = ep.get("aired").and_then(Value::as_str) else {
                continue;
            };
            let Ok(nd) = NaiveDate::parse_from_str(aired, "%Y-%m-%d") else {
                continue;
            };
            if nd < today {
                continue;
            }
            let season = ep
                .get("seasonNumber")
                .and_then(Value::as_i64)
                .map(|v| v as i32);
            let number = ep.get("number").and_then(Value::as_i64).map(|v| v as i32);
            if season.is_none() || number.is_none() {
                continue;
            }
            sightings.push(RawSighting {
                source: "tvdb".to_string(),
                source_key: format!("tvdb:{tvdb_id}"),
                kind: "tv".to_string(),
                title: item.title.clone(),
                year: item.year,
                imdb_id: None,
                tmdb_id: None,
                tvdb_id: Some(tvdb_id),
                tvmaze_id: None,
                milestone: "episode_air".to_string(),
                premiere_kind: match (season, number) {
                    (Some(1), Some(1)) => Some("new_series".to_string()),
                    (Some(s), Some(1)) if s > 1 => Some("returning_season".to_string()),
                    _ => Some("episode".to_string()),
                },
                season,
                episode: number,
                episode_title: ep.get("name").and_then(Value::as_str).map(str::to_string),
                observed_time_utc: Some(
                    Utc.from_utc_datetime(&nd.and_hms_opt(0, 0, 0).expect("valid")),
                ),
                has_exact_time: false,
                network: None,
                genre: None,
                poster_url: None,
                backdrop_url: None,
                popularity_users: 0,
                air_schedule: None,
                is_new_series: season == Some(1) && number == Some(1),
                source_added_at: None,
                source_url: format!("https://thetvdb.com/series/{tvdb_id}"),
                excerpt: ep
                    .get("overview")
                    .and_then(Value::as_str)
                    .map(str::to_string),
                ..Default::default()
            });
        }
    }

    Ok(SourceBatchResult {
        source: "tvdb".to_string(),
        sightings,
        http_fetched: true,
        ..Default::default()
    })
}
