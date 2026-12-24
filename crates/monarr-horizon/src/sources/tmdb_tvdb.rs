use crate::http::{FetchOutcome, PoliteHttpClient};
use crate::sources::{RawSighting, SourceBatchResult};
use chrono::{NaiveDate, TimeZone, Utc};
use monarr_core::Result;
use monarr_db::Database;
use serde_json::Value;

const TMDB_API_BASE: &str = "https://api.themoviedb.org/3";
const TVDB_API_BASE: &str = "https://api4.thetvdb.com/v4";
const MAX_TVDB_SERIES_PER_RUN: usize = 100;
const MAX_TVDB_EPISODE_PAGES: u32 = 25;
/// The last series checked, so that a large library is covered over several runs.
const TVDB_CURSOR_KV_KEY: &str = "horizon:tvdb_series_cursor";

pub(crate) fn is_tmdb_v4_bearer(api_key: &str) -> bool {
    let secret = api_key.trim();
    secret.len() > 40 && secret.contains('.')
}

fn build_tmdb_url(
    base_url: &str,
    path: &str,
    api_key: &str,
    extra_params: &[(&str, &str)],
) -> Result<(String, Option<String>)> {
    let secret = api_key.trim();
    let is_bearer = is_tmdb_v4_bearer(secret);
    let raw = format!(
        "{}/{}",
        base_url.trim_end_matches('/'),
        path.trim_start_matches('/')
    );
    let mut url = url::Url::parse(&raw)
        .map_err(|e| monarr_core::MonarrError::Config(format!("invalid tmdb URL: {e}")))?;
    {
        let mut pairs = url.query_pairs_mut();
        if !is_bearer {
            pairs.append_pair("api_key", secret);
        }
        for (k, v) in extra_params {
            pairs.append_pair(k, v);
        }
    }
    Ok((url.to_string(), is_bearer.then(|| secret.to_string())))
}

pub async fn collect_tmdb(
    http: &PoliteHttpClient,
    db: &Database,
    api_key: &str,
) -> Result<SourceBatchResult> {
    collect_tmdb_with_base(
        http,
        db,
        api_key,
        TMDB_API_BASE,
        monarr_kernel::http::IpScopePolicy::PublicOnly,
    )
    .await
}

pub(crate) async fn collect_tmdb_with_base(
    http: &PoliteHttpClient,
    db: &Database,
    api_key: &str,
    base_url: &str,
    #[cfg_attr(not(test), allow(unused_variables))] policy: monarr_kernel::http::IpScopePolicy,
) -> Result<SourceBatchResult> {
    let (url, bearer) = build_tmdb_url(
        base_url,
        "/movie/upcoming",
        api_key,
        &[("language", "en-US"), ("page", "1")],
    )?;
    let body = match fetch_tmdb(http, db, &url, bearer.as_deref(), policy).await? {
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
        let (detail_url, detail_bearer) = build_tmdb_url(
            base_url,
            &format!("/movie/{tmdb_id}"),
            api_key,
            &[("append_to_response", "release_dates,external_ids")],
        )?;
        if let Ok(FetchOutcome::Fetched { body: det_body, .. }) =
            fetch_tmdb(http, db, &detail_url, detail_bearer.as_deref(), policy).await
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
    let (tv_trend_url, tv_bearer) = build_tmdb_url(
        base_url,
        "/trending/tv/week",
        api_key,
        &[("language", "en-US")],
    )?;
    if let Ok(FetchOutcome::Fetched { body: tv_body, .. }) =
        fetch_tmdb(http, db, &tv_trend_url, tv_bearer.as_deref(), policy).await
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

async fn fetch_tmdb(
    http: &PoliteHttpClient,
    db: &Database,
    url: &str,
    bearer: Option<&str>,
    #[cfg_attr(not(test), allow(unused_variables))] policy: monarr_kernel::http::IpScopePolicy,
) -> Result<FetchOutcome> {
    #[cfg(test)]
    {
        http.get_text_with_policy_and_bearer_for_test("tmdb", url, bearer, Some(db), false, policy)
            .await
    }
    #[cfg(not(test))]
    {
        match bearer {
            Some(tok) => {
                http.get_text_with_bearer("tmdb", url, tok, Some(db), false)
                    .await
            }
            None => http.get_text("tmdb", url, Some(db), false).await,
        }
    }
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

fn item_tvdb_id(item: &monarr_core::CatalogItem) -> Option<u64> {
    item.metadata_json
        .get("tvdb_id")
        .and_then(Value::as_u64)
        .or_else(|| {
            let id = item.external_id.as_deref()?.strip_prefix("tvdb:")?;
            id.parse().ok()
        })
}

/// The series to check in one run: those after `cursor`, then from the start again.
fn series_for_run<T>(mut series: Vec<(u64, T)>, cursor: u64) -> Vec<(u64, T)> {
    series.sort_by_key(|(id, _)| *id);
    let next = series.partition_point(|(id, _)| *id <= cursor);
    series.rotate_left(next);
    series.truncate(MAX_TVDB_SERIES_PER_RUN);
    series
}

pub async fn collect_tvdb(
    http: &PoliteHttpClient,
    db: &Database,
    api_key: &str,
) -> Result<SourceBatchResult> {
    collect_tvdb_with_base(
        http,
        db,
        api_key,
        TVDB_API_BASE,
        monarr_kernel::http::IpScopePolicy::PublicOnly,
    )
    .await
}

pub(crate) async fn collect_tvdb_with_base(
    http: &PoliteHttpClient,
    db: &Database,
    api_key: &str,
    base_url: &str,
    #[cfg_attr(not(test), allow(unused_variables))] policy: monarr_kernel::http::IpScopePolicy,
) -> Result<SourceBatchResult> {
    // TVDB v4 login via Horizon's rate-limited, circuit-broken, SSRF-safe HTTP helper.
    let login_url = format!("{}/login", base_url.trim_end_matches('/'));
    let login_payload = serde_json::json!({ "apikey": api_key });
    #[cfg(test)]
    let login_json = http
        .post_json_bounded_with_policy_for_test(
            "tvdb",
            &login_url,
            &login_payload,
            1024 * 1024,
            policy,
        )
        .await?;
    #[cfg(not(test))]
    let login_json = http
        .post_json_bounded("tvdb", &login_url, &login_payload, 1024 * 1024)
        .await?;
    let Some(token) = login_json.pointer("/data/token").and_then(Value::as_str) else {
        return Err(monarr_core::MonarrError::Network(
            "tvdb login response missing token".into(),
        ));
    };

    // Enrich TV catalog items that have tvdb_id configured in monarr_db.
    let tv_items = db
        .list_catalog_items(Some(monarr_core::MediaKind::Tv))
        .await?;
    let series = tv_items
        .into_iter()
        .filter_map(|item| Some((item_tvdb_id(&item)?, item)))
        .collect();
    let cursor = db.get_kv(TVDB_CURSOR_KV_KEY).await.ok().flatten();
    let cursor = cursor.and_then(|v| v.as_u64()).unwrap_or(0);
    let mut checked = None;
    let today = Utc::now().date_naive();
    let mut sightings = Vec::new();
    for (tvdb_id, item) in series_for_run(series, cursor) {
        // Paused after repeated failures: the next run continues here.
        if http.breaker_for("tvdb").check_ready().is_err() {
            break;
        }
        checked = Some(tvdb_id);
        for page in 0..MAX_TVDB_EPISODE_PAGES {
            let url = format!(
                "{}/series/{tvdb_id}/episodes/default?page={page}",
                base_url.trim_end_matches('/')
            );
            #[cfg(test)]
            let fetched = http
                .get_text_with_policy_and_bearer_for_test(
                    "tvdb",
                    &url,
                    Some(token),
                    Some(db),
                    false,
                    policy,
                )
                .await;
            #[cfg(not(test))]
            let fetched = http
                .get_text_with_bearer("tvdb", &url, token, Some(db), false)
                .await;
            let Ok(FetchOutcome::Fetched { body, .. }) = fetched else {
                break;
            };
            let Ok(val) = serde_json::from_str::<Value>(&body) else {
                break;
            };
            let Some(eps) = val.pointer("/data/episodes").and_then(Value::as_array) else {
                break;
            };
            if eps.is_empty() {
                break;
            }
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
            let has_next = val
                .pointer("/links/next")
                .and_then(Value::as_str)
                .is_some_and(|s| !s.trim().is_empty());
            if !has_next {
                break;
            }
        }
    }

    if let Some(last) = checked {
        let _ = db.set_kv(TVDB_CURSOR_KV_KEY, &last.into()).await;
    }

    Ok(SourceBatchResult {
        source: "tvdb".to_string(),
        sightings,
        http_fetched: true,
        ..Default::default()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_large_library_is_covered_over_several_runs() {
        let library: Vec<(u64, ())> = (1..=250).rev().map(|id| (id, ())).collect();
        let mut cursor = 0;
        let mut seen = Vec::new();
        for _ in 0..3 {
            let run = series_for_run(library.clone(), cursor);
            assert_eq!(run.len(), MAX_TVDB_SERIES_PER_RUN);
            seen.extend(run.iter().map(|(id, _)| *id));
            cursor = *seen.last().unwrap();
        }
        assert!(seen.iter().copied().eq((1..=250).chain(1..=50)));
        assert_eq!(series_for_run(vec![(7, ())], 7), [(7, ())]);
    }
}
