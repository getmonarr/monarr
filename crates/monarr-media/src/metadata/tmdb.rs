use crate::metadata::rate_limit::ProviderRateLimiter;
use chrono::{DateTime, NaiveDate, Utc};
use monarr_core::{MonarrError, Result, SecretString};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::Arc;

const DEFAULT_TMDB_BASE_URL: &str = "https://api.themoviedb.org/3";
pub const TMDB_IMAGE_POSTER_BASE: &str = "https://image.tmdb.org/t/p/w342";
pub const TMDB_IMAGE_FANART_BASE: &str = "https://image.tmdb.org/t/p/w1280";

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetadataLookupCandidate {
    pub kind: String,
    pub title: String,
    pub year: Option<u16>,
    pub overview: Option<String>,
    pub network_or_studio: Option<String>,
    pub poster_url: Option<String>,
    pub fanart_url: Option<String>,
    pub provider: String,
    pub tmdb_id: Option<u64>,
    pub tvdb_id: Option<u64>,
    pub tvmaze_id: Option<u64>,
    pub imdb_id: Option<String>,
    #[serde(default)]
    pub in_library: bool,
    #[serde(default)]
    pub catalog_item_id: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArtworkCandidateInfo {
    pub source: String,
    pub kind: String,
    pub source_ref: String,
    pub preview_url: String,
    pub width: Option<i64>,
    pub height: Option<i64>,
    pub vote_average: Option<f64>,
    pub pinned: bool,
}

#[derive(Debug, Clone, Default)]
pub struct TmdbFindResult {
    pub movie_id: Option<u64>,
    pub tv_id: Option<u64>,
}

#[derive(Debug, Clone, Default)]
pub struct TmdbSeasonPoster {
    pub season_number: i32,
    pub poster_url: Option<String>,
}

#[derive(Debug, Clone, Default)]
pub struct TmdbMovieDetail {
    pub tmdb_id: u64,
    pub imdb_id: Option<String>,
    pub title: String,
    pub original_title: Option<String>,
    pub alternative_titles: Vec<String>,
    pub year: Option<u16>,
    pub status: String,
    pub in_cinemas: Option<DateTime<Utc>>,
    pub digital_release: Option<DateTime<Utc>>,
    pub physical_release: Option<DateTime<Utc>>,
    pub runtime: u32,
    pub certification: Option<String>,
    pub studio: Option<String>,
    pub overview: Option<String>,
    pub genres: Vec<String>,
    pub collection_tmdb_id: Option<u64>,
    pub collection_title: Option<String>,
    pub poster_url: Option<String>,
    pub fanart_url: Option<String>,
    pub poster_candidates: Vec<ArtworkCandidateInfo>,
    pub fanart_candidates: Vec<ArtworkCandidateInfo>,
}

#[derive(Debug, Clone, Default)]
pub struct TmdbTvDetail {
    pub tmdb_id: u64,
    pub tvdb_id: Option<u64>,
    pub imdb_id: Option<String>,
    pub title: String,
    pub year: Option<u16>,
    pub status: String,
    pub runtime: u32,
    pub certification: Option<String>,
    pub network: Option<String>,
    pub overview: Option<String>,
    pub genres: Vec<String>,
    pub poster_url: Option<String>,
    pub fanart_url: Option<String>,
    pub seasons: Vec<TmdbSeasonPoster>,
    pub poster_candidates: Vec<ArtworkCandidateInfo>,
    pub fanart_candidates: Vec<ArtworkCandidateInfo>,
}

#[derive(Clone)]
pub struct TmdbClient {
    http: reqwest::Client,
    base_url: String,
    api_key: SecretString,
    limiter: Arc<ProviderRateLimiter>,
}

impl TmdbClient {
    pub fn new(
        http: reqwest::Client,
        base_url: Option<&str>,
        api_key: SecretString,
        limiter: Arc<ProviderRateLimiter>,
    ) -> Self {
        let base = base_url
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_TMDB_BASE_URL)
            .trim_end_matches('/')
            .to_string();
        Self {
            http,
            base_url: base,
            api_key,
            limiter,
        }
    }

    fn is_bearer_token(&self) -> bool {
        let s = self.api_key.expose_secret().trim();
        s.len() > 40 && s.contains('.')
    }

    async fn get_json(&self, path: &str, extra_query: &[(&str, &str)]) -> Result<Value> {
        self.limiter.acquire().await;
        let path_clean = path.trim_start_matches('/');
        let mut url = url::Url::parse(&format!("{}/{path_clean}", self.base_url))
            .map_err(|e| MonarrError::Config(format!("invalid TMDB URL: {e}")))?;
        {
            let mut pairs = url.query_pairs_mut();
            if !self.is_bearer_token() {
                pairs.append_pair("api_key", self.api_key.expose_secret().trim());
            }
            for (k, v) in extra_query {
                pairs.append_pair(k, v);
            }
        }
        let mut req = self.http.get(url).timeout(std::time::Duration::from_secs(5));
        if self.is_bearer_token() {
            req = req.bearer_auth(self.api_key.expose_secret().trim());
        }
        let resp = req
            .send()
            .await
            .map_err(|e| MonarrError::Network(format!("TMDB request failed for '{path}': {e}")))?;

        if resp.status() == reqwest::StatusCode::TOO_MANY_REQUESTS {
            let retry_after = resp
                .headers()
                .get(reqwest::header::RETRY_AFTER)
                .and_then(|v| v.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(5);
            self.limiter.note_retry_after(retry_after).await;
            return Err(MonarrError::Network(format!(
                "TMDB rate limited on '{path}' (retry after {retry_after}s)"
            )));
        }
        if resp.status() == reqwest::StatusCode::UNAUTHORIZED {
            return Err(MonarrError::Policy(
                "TMDB rejected API key (401 Unauthorized)".into(),
            ));
        }
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "TMDB returned HTTP {} for '{path}'",
                resp.status()
            )));
        }
        resp.json::<Value>()
            .await
            .map_err(|e| MonarrError::Parse(format!("TMDB JSON decode error on '{path}': {e}")))
    }

    pub async fn verify_key(&self) -> Result<String> {
        let val = self.get_json("configuration", &[]).await?;
        let has_images = val.get("images").is_some();
        Ok(if has_images {
            "TMDB Connected".to_string()
        } else {
            "TMDB Connected (minimal configuration)".to_string()
        })
    }

    pub async fn search_movie(
        &self,
        query: &str,
        year: Option<i32>,
    ) -> Result<Vec<MetadataLookupCandidate>> {
        let yr_str = year.map(|y| y.to_string());
        let mut params = vec![("query", query), ("include_adult", "false")];
        if let Some(ref y) = yr_str {
            params.push(("year", y.as_str()));
        }
        let val = self.get_json("search/movie", &params).await?;
        let mut out = Vec::new();
        for row in val
            .get("results")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .take(12)
        {
            let Some(id) = row.get("id").and_then(Value::as_u64) else {
                continue;
            };
            let title = row
                .get("title")
                .or_else(|| row.get("original_title"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if title.is_empty() {
                continue;
            }
            let year_u = row
                .get("release_date")
                .and_then(Value::as_str)
                .and_then(parse_year_prefix);
            let poster_url = row
                .get("poster_path")
                .and_then(Value::as_str)
                .map(|p| format!("{TMDB_IMAGE_POSTER_BASE}{p}"));
            let fanart_url = row
                .get("backdrop_path")
                .and_then(Value::as_str)
                .map(|p| format!("{TMDB_IMAGE_FANART_BASE}{p}"));
            out.push(MetadataLookupCandidate {
                kind: "movie".to_string(),
                title,
                year: year_u,
                overview: row
                    .get("overview")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned),
                network_or_studio: None,
                poster_url,
                fanart_url,
                provider: "tmdb".to_string(),
                tmdb_id: Some(id),
                tvdb_id: None,
                tvmaze_id: None,
                imdb_id: None,
                in_library: false,
                catalog_item_id: None,
            });
        }
        Ok(out)
    }

    pub async fn search_tv(
        &self,
        query: &str,
        year: Option<i32>,
    ) -> Result<Vec<MetadataLookupCandidate>> {
        let yr_str = year.map(|y| y.to_string());
        let mut params = vec![("query", query), ("include_adult", "false")];
        if let Some(ref y) = yr_str {
            params.push(("first_air_date_year", y.as_str()));
        }
        let val = self.get_json("search/tv", &params).await?;
        let mut out = Vec::new();
        for row in val
            .get("results")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .take(12)
        {
            let Some(id) = row.get("id").and_then(Value::as_u64) else {
                continue;
            };
            let title = row
                .get("name")
                .or_else(|| row.get("original_name"))
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string();
            if title.is_empty() {
                continue;
            }
            let year_u = row
                .get("first_air_date")
                .and_then(Value::as_str)
                .and_then(parse_year_prefix);
            let poster_url = row
                .get("poster_path")
                .and_then(Value::as_str)
                .map(|p| format!("{TMDB_IMAGE_POSTER_BASE}{p}"));
            let fanart_url = row
                .get("backdrop_path")
                .and_then(Value::as_str)
                .map(|p| format!("{TMDB_IMAGE_FANART_BASE}{p}"));
            out.push(MetadataLookupCandidate {
                kind: "tv".to_string(),
                title,
                year: year_u,
                overview: row
                    .get("overview")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned),
                network_or_studio: None,
                poster_url,
                fanart_url,
                provider: "tmdb".to_string(),
                tmdb_id: Some(id),
                tvdb_id: None,
                tvmaze_id: None,
                imdb_id: None,
                in_library: false,
                catalog_item_id: None,
            });
        }
        Ok(out)
    }

    pub async fn find_by_external_id(
        &self,
        external_id: &str,
        external_source: &str,
    ) -> Result<TmdbFindResult> {
        let val = self
            .get_json(
                &format!("find/{external_id}"),
                &[("external_source", external_source)],
            )
            .await?;
        let movie_id = val
            .get("movie_results")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|r| r.get("id"))
            .and_then(Value::as_u64);
        let tv_id = val
            .get("tv_results")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|r| r.get("id"))
            .and_then(Value::as_u64);
        Ok(TmdbFindResult { movie_id, tv_id })
    }

    pub async fn movie_detail(&self, tmdb_id: u64) -> Result<TmdbMovieDetail> {
        let det = self
            .get_json(
                &format!("movie/{tmdb_id}"),
                &[
                    (
                        "append_to_response",
                        "release_dates,external_ids,alternative_titles,images",
                    ),
                    ("include_image_language", "en,null"),
                ],
            )
            .await?;

        let title = det
            .get("title")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let original_title = det
            .get("original_title")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let year = det
            .get("release_date")
            .and_then(Value::as_str)
            .and_then(parse_year_prefix);
        let overview = det
            .get("overview")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let runtime = det.get("runtime").and_then(Value::as_u64).unwrap_or(0) as u32;
        let studio = det
            .get("production_companies")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|c| c.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let genres = parse_genres(&det);
        let imdb_id = det
            .pointer("/external_ids/imdb_id")
            .or_else(|| det.get("imdb_id"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let collection_tmdb_id = det.pointer("/belongs_to_collection/id").and_then(Value::as_u64);
        let collection_title = det
            .pointer("/belongs_to_collection/name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);

        let alternative_titles: Vec<String> = det
            .pointer("/alternative_titles/titles")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|r| r.get("title").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .take(12)
            .map(ToOwned::to_owned)
            .collect();

        let ParsedReleaseDates {
            in_cinemas,
            digital_release,
            physical_release,
            certification,
        } = parse_movie_release_dates(&det);

        let status_raw = det
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("Released");
        let status = match status_raw.to_ascii_lowercase().as_str() {
            "in production" | "post production" | "planned" => "announced",
            "rumored" => "tba",
            _ if in_cinemas.is_some_and(|d| d <= Utc::now())
                && digital_release.is_none_or(|d| d > Utc::now())
                && physical_release.is_none_or(|d| d > Utc::now()) =>
            {
                "in_cinemas"
            }
            _ => "released",
        }
        .to_string();

        let poster_url = det
            .get("poster_path")
            .and_then(Value::as_str)
            .map(|p| format!("{TMDB_IMAGE_POSTER_BASE}{p}"));
        let fanart_url = det
            .get("backdrop_path")
            .and_then(Value::as_str)
            .map(|p| format!("{TMDB_IMAGE_FANART_BASE}{p}"));

        let (poster_candidates, fanart_candidates) = parse_image_candidates(&det);

        Ok(TmdbMovieDetail {
            tmdb_id,
            imdb_id,
            title,
            original_title,
            alternative_titles,
            year,
            status,
            in_cinemas,
            digital_release,
            physical_release,
            runtime,
            certification,
            studio,
            overview,
            genres,
            collection_tmdb_id,
            collection_title,
            poster_url,
            fanart_url,
            poster_candidates,
            fanart_candidates,
        })
    }

    pub async fn tv_detail(&self, tmdb_id: u64) -> Result<TmdbTvDetail> {
        let det = self
            .get_json(
                &format!("tv/{tmdb_id}"),
                &[
                    ("append_to_response", "external_ids,content_ratings,images"),
                    ("include_image_language", "en,null"),
                ],
            )
            .await?;

        let title = det
            .get("name")
            .and_then(Value::as_str)
            .unwrap_or("")
            .trim()
            .to_string();
        let year = det
            .get("first_air_date")
            .and_then(Value::as_str)
            .and_then(parse_year_prefix);
        let overview = det
            .get("overview")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let tvdb_id = det.pointer("/external_ids/tvdb_id").and_then(Value::as_u64);
        let imdb_id = det
            .pointer("/external_ids/imdb_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let runtime = det
            .get("episode_run_time")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(Value::as_u64)
            .unwrap_or(0) as u32;
        let network = det
            .get("networks")
            .and_then(Value::as_array)
            .and_then(|a| a.first())
            .and_then(|n| n.get("name"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let genres = parse_genres(&det);
        let certification = det
            .pointer("/content_ratings/results")
            .and_then(Value::as_array)
            .and_then(|arr| {
                arr.iter()
                    .find(|r| r.get("iso_3166_1").and_then(Value::as_str) == Some("US"))
                    .or_else(|| arr.first())
            })
            .and_then(|r| r.get("rating"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned);
        let status = match det
            .get("status")
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_ascii_lowercase()
            .as_str()
        {
            "ended" | "canceled" => "ended",
            "in production" | "planned" => "upcoming",
            _ => "continuing",
        }
        .to_string();

        let poster_url = det
            .get("poster_path")
            .and_then(Value::as_str)
            .map(|p| format!("{TMDB_IMAGE_POSTER_BASE}{p}"));
        let fanart_url = det
            .get("backdrop_path")
            .and_then(Value::as_str)
            .map(|p| format!("{TMDB_IMAGE_FANART_BASE}{p}"));

        let seasons = det
            .get("seasons")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|s| {
                let sn = s.get("season_number").and_then(Value::as_i64)? as i32;
                let poster = s
                    .get("poster_path")
                    .and_then(Value::as_str)
                    .map(|p| format!("{TMDB_IMAGE_POSTER_BASE}{p}"));
                Some(TmdbSeasonPoster {
                    season_number: sn,
                    poster_url: poster,
                })
            })
            .collect();

        let (poster_candidates, fanart_candidates) = parse_image_candidates(&det);

        Ok(TmdbTvDetail {
            tmdb_id,
            tvdb_id,
            imdb_id,
            title,
            year,
            status,
            runtime,
            certification,
            network,
            overview,
            genres,
            poster_url,
            fanart_url,
            seasons,
            poster_candidates,
            fanart_candidates,
        })
    }

    pub async fn images(
        &self,
        is_movie: bool,
        tmdb_id: u64,
    ) -> Result<(Vec<ArtworkCandidateInfo>, Vec<ArtworkCandidateInfo>)> {
        let path = if is_movie {
            format!("movie/{tmdb_id}/images")
        } else {
            format!("tv/{tmdb_id}/images")
        };
        let val = self
            .get_json(&path, &[("include_image_language", "en,null")])
            .await?;
        Ok(parse_image_candidates_from_images(&val))
    }
}

fn parse_year_prefix(raw: &str) -> Option<u16> {
    raw.trim().get(..4)?.parse::<u16>().ok()
}

fn parse_genres(val: &Value) -> Vec<String> {
    val.get("genres")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|g| g.get("name").and_then(Value::as_str))
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned)
        .collect()
}

fn parse_tmdb_date(raw: &str) -> Option<DateTime<Utc>> {
    let trimmed = raw.trim();
    DateTime::parse_from_rfc3339(trimmed)
        .map(|d| d.with_timezone(&Utc))
        .ok()
        .or_else(|| {
            NaiveDate::parse_from_str(trimmed.get(..10)?, "%Y-%m-%d")
                .ok()
                .and_then(|nd| nd.and_hms_opt(0, 0, 0))
                .map(|ndt| ndt.and_utc())
        })
}

struct ParsedReleaseDates {
    in_cinemas: Option<DateTime<Utc>>,
    digital_release: Option<DateTime<Utc>>,
    physical_release: Option<DateTime<Utc>>,
    certification: Option<String>,
}

fn parse_movie_release_dates(det: &Value) -> ParsedReleaseDates {
    let countries = det
        .pointer("/release_dates/results")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let preferred = countries
        .iter()
        .find(|c| c.get("iso_3166_1").and_then(Value::as_str) == Some("US"))
        .into_iter()
        .chain(
            countries
                .iter()
                .filter(|c| c.get("iso_3166_1").and_then(Value::as_str) != Some("US")),
        );

    let mut in_cinemas: Option<DateTime<Utc>> = None;
    let mut digital: Option<DateTime<Utc>> = None;
    let mut physical: Option<DateTime<Utc>> = None;
    let mut cert: Option<String> = None;

    for country in preferred {
        let is_us = country.get("iso_3166_1").and_then(Value::as_str) == Some("US");
        for rel in country
            .get("release_dates")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if cert.is_none() && is_us {
                cert = rel
                    .get("certification")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
            }
            let rtype = rel.get("type").and_then(Value::as_u64).unwrap_or(0);
            let Some(dt) = rel
                .get("release_date")
                .and_then(Value::as_str)
                .and_then(parse_tmdb_date)
            else {
                continue;
            };
            match rtype {
                2 | 3 => {
                    in_cinemas = Some(in_cinemas.map_or(dt, |cur| cur.min(dt)));
                }
                4 => {
                    digital = Some(digital.map_or(dt, |cur| cur.min(dt)));
                }
                5 => {
                    physical = Some(physical.map_or(dt, |cur| cur.min(dt)));
                }
                _ => {}
            }
        }
        if in_cinemas.is_some() && digital.is_some() && physical.is_some() && cert.is_some() {
            break;
        }
    }

    if in_cinemas.is_none() {
        in_cinemas = det
            .get("release_date")
            .and_then(Value::as_str)
            .and_then(parse_tmdb_date);
    }

    ParsedReleaseDates {
        in_cinemas,
        digital_release: digital,
        physical_release: physical,
        certification: cert,
    }
}

fn parse_image_candidates(det: &Value) -> (Vec<ArtworkCandidateInfo>, Vec<ArtworkCandidateInfo>) {
    match det.get("images") {
        Some(images) => parse_image_candidates_from_images(images),
        None => (Vec::new(), Vec::new()),
    }
}

fn parse_image_candidates_from_images(
    images: &Value,
) -> (Vec<ArtworkCandidateInfo>, Vec<ArtworkCandidateInfo>) {
    let parse_list = |key: &str, kind: &str, base: &str| -> Vec<ArtworkCandidateInfo> {
        let mut items: Vec<ArtworkCandidateInfo> = images
            .get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|row| {
                let fp = row.get("file_path").and_then(Value::as_str)?.trim();
                if fp.is_empty() {
                    return None;
                }
                let url = format!("{base}{fp}");
                Some(ArtworkCandidateInfo {
                    source: "tmdb".to_string(),
                    kind: kind.to_string(),
                    source_ref: url.clone(),
                    preview_url: url,
                    width: row.get("width").and_then(Value::as_i64),
                    height: row.get("height").and_then(Value::as_i64),
                    vote_average: row.get("vote_average").and_then(Value::as_f64),
                    pinned: false,
                })
            })
            .collect();
        items.sort_by(|a, b| {
            b.vote_average
                .unwrap_or(0.0)
                .total_cmp(&a.vote_average.unwrap_or(0.0))
        });
        items.truncate(10);
        items
    };

    (
        parse_list("posters", "poster", TMDB_IMAGE_POSTER_BASE),
        parse_list("backdrops", "fanart", TMDB_IMAGE_FANART_BASE),
    )
}
