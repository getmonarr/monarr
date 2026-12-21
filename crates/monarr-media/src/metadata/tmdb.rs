use crate::metadata::rate_limit::ProviderRateLimiter;
use chrono::{DateTime, NaiveDate, Utc};
use monarr_core::{MonarrError, Result, SecretString};
use monarr_kernel::memory::LruCache;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

const DEFAULT_TMDB_BASE_URL: &str = "https://api.themoviedb.org/3";
pub const TMDB_IMAGE_POSTER_BASE: &str = "https://image.tmdb.org/t/p/w342";
pub const TMDB_IMAGE_FANART_BASE: &str = "https://image.tmdb.org/t/p/w1280";
pub const TMDB_CACHE_CAP: usize = 128;
const TMDB_CACHE_TTL: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MetadataLookupCandidate {
    pub kind: String,
    pub title: String,
    pub year: Option<u16>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub original_language: Option<String>,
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

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TmdbProductionCompany {
    pub id: Option<u64>,
    pub name: String,
    pub origin_country: Option<String>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TmdbGenre {
    pub id: u64,
    pub name: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TmdbMediaSummary {
    pub id: u64,
    pub media_type: String,
    pub title: String,
    pub year: Option<u16>,
    pub release_date: Option<String>,
    pub overview: Option<String>,
    pub poster_url: Option<String>,
    pub fanart_url: Option<String>,
    pub vote_average: Option<f64>,
    pub vote_count: Option<u64>,
    pub popularity: Option<f64>,
    pub genre_ids: Vec<u64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TmdbPagedResults {
    pub page: u32,
    pub total_pages: u32,
    pub total_results: u64,
    pub results: Vec<TmdbMediaSummary>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TmdbEpisodeSummary {
    pub id: Option<u64>,
    pub episode_number: i32,
    pub season_number: i32,
    pub name: String,
    pub overview: Option<String>,
    pub air_date: Option<String>,
    pub runtime: Option<u32>,
    pub still_url: Option<String>,
    pub vote_average: Option<f64>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TmdbSeasonDetail {
    pub tmdb_id: u64,
    pub season_number: i32,
    pub name: String,
    pub overview: Option<String>,
    pub air_date: Option<String>,
    pub poster_url: Option<String>,
    pub episodes: Vec<TmdbEpisodeSummary>,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct TmdbListDetail {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub item_count: u64,
    pub page: u32,
    pub total_pages: u32,
    pub items: Vec<TmdbMediaSummary>,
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
    pub vote_average: Option<f64>,
    pub vote_count: Option<u64>,
    pub production_companies: Vec<TmdbProductionCompany>,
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
    pub vote_average: Option<f64>,
    pub vote_count: Option<u64>,
    pub production_companies: Vec<TmdbProductionCompany>,
}

#[derive(Clone)]
pub struct TmdbClient {
    http: reqwest::Client,
    base_url: String,
    api_key: SecretString,
    limiter: Arc<ProviderRateLimiter>,
    cache: Arc<Mutex<LruCache<String, (Instant, Value)>>>,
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
            cache: Arc::new(Mutex::new(LruCache::new(TMDB_CACHE_CAP))),
        }
    }

    fn is_bearer_token(&self) -> bool {
        let s = self.api_key.expose_secret().trim();
        s.len() > 40 && s.contains('.')
    }

    async fn get_json(&self, path: &str, extra_query: &[(&str, &str)]) -> Result<Value> {
        let path_clean = path.trim_start_matches('/');
        let cache_key = if extra_query.is_empty() {
            path_clean.to_string()
        } else {
            let qs: Vec<String> = extra_query
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect();
            format!("{path_clean}?{}", qs.join("&"))
        };
        {
            let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            if let Some((inserted_at, cached_val)) = guard.get(&cache_key) {
                if inserted_at.elapsed() < TMDB_CACHE_TTL {
                    return Ok(cached_val.clone());
                }
            }
        }

        self.limiter.acquire().await;
        let mut url = url::Url::parse(&self.base_url)
            .map_err(|e| MonarrError::Config(format!("invalid TMDB URL: {e}")))?;
        {
            let mut segs = url
                .path_segments_mut()
                .map_err(|_| MonarrError::Config("TMDB base URL cannot be a base".into()))?;
            segs.pop_if_empty();
            for seg in path_clean.split('/') {
                if seg.is_empty() || seg == "." || seg == ".." {
                    return Err(MonarrError::Policy("invalid TMDB API path segment".into()));
                }
                segs.push(seg);
            }
        }
        {
            let mut pairs = url.query_pairs_mut();
            if !self.is_bearer_token() {
                pairs.append_pair("api_key", self.api_key.expose_secret().trim());
            }
            for (k, v) in extra_query {
                pairs.append_pair(k, v);
            }
        }
        let mut req = self
            .http
            .get(url)
            .timeout(std::time::Duration::from_secs(5));
        if self.is_bearer_token() {
            req = req.bearer_auth(self.api_key.expose_secret().trim());
        }
        let resp = req.send().await.map_err(|e| {
            MonarrError::Network(format!(
                "TMDB request failed for '{path}': {}",
                monarr_kernel::redact_error(&e)
            ))
        })?;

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
        if resp.status() == reqwest::StatusCode::NOT_FOUND {
            return Err(MonarrError::NotFound(format!(
                "TMDB resource not found for '{path}'"
            )));
        }
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "TMDB returned HTTP {} for '{path}'",
                resp.status()
            )));
        }
        let val = monarr_kernel::read_bounded_json::<Value>(resp, 8 * 1024 * 1024).await?;
        {
            let mut guard = self.cache.lock().unwrap_or_else(|e| e.into_inner());
            guard.insert(cache_key, (Instant::now(), val.clone()));
        }
        Ok(val)
    }

    pub async fn verify_key(&self) -> Result<String> {
        let val = self.get_json("configuration", &[]).await?;
        if val.get("success").and_then(Value::as_bool) == Some(false)
            || val
                .pointer("/images/secure_base_url")
                .and_then(Value::as_str)
                .is_none_or(|url| url.trim().is_empty())
        {
            return Err(MonarrError::Parse(
                "TMDB did not return a valid configuration".into(),
            ));
        }
        Ok("TMDB Connected".to_string())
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
                original_language: super::lookup_language(&row["original_language"]),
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
                original_language: super::lookup_language(&row["original_language"]),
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

    fn validate_path_segment(raw: &str, label: &str) -> Result<String> {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.len() > 64
            || !trimmed
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        {
            return Err(MonarrError::Policy(format!(
                "invalid TMDB {label} path segment"
            )));
        }
        Ok(trimmed.to_string())
    }

    pub async fn find_by_external_id(
        &self,
        external_id: &str,
        external_source: &str,
    ) -> Result<TmdbFindResult> {
        let clean_id = Self::validate_path_segment(external_id, "external_id")?;
        let clean_source = Self::validate_path_segment(external_source, "external_source")?;
        let val = self
            .get_json(
                &format!("find/{clean_id}"),
                &[("external_source", clean_source.as_str())],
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
        let collection_tmdb_id = det
            .pointer("/belongs_to_collection/id")
            .and_then(Value::as_u64);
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
        let vote_average = det.get("vote_average").and_then(Value::as_f64);
        let vote_count = det.get("vote_count").and_then(Value::as_u64);
        let production_companies = parse_production_companies(&det);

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
            vote_average,
            vote_count,
            production_companies,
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
        let vote_average = det.get("vote_average").and_then(Value::as_f64);
        let vote_count = det.get("vote_count").and_then(Value::as_u64);
        let production_companies = parse_production_companies(&det);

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
            vote_average,
            vote_count,
            production_companies,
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

    pub async fn trending(
        &self,
        media_type: &str,
        time_window: &str,
        page: u32,
    ) -> Result<TmdbPagedResults> {
        let mt = match media_type.trim().to_ascii_lowercase().as_str() {
            "movie" => "movie",
            "tv" => "tv",
            _ => "all",
        };
        let win = if time_window.trim().eq_ignore_ascii_case("week") {
            "week"
        } else {
            "day"
        };
        let page_s = page.max(1).to_string();
        let val = self
            .get_json(
                &format!("trending/{mt}/{win}"),
                &[("page", page_s.as_str())],
            )
            .await?;
        Ok(parse_paged_results(&val, mt))
    }

    pub async fn popular(&self, media_type: &str, page: u32) -> Result<TmdbPagedResults> {
        let mt = if media_type.trim().eq_ignore_ascii_case("tv") {
            "tv"
        } else {
            "movie"
        };
        let page_s = page.max(1).to_string();
        let val = self
            .get_json(&format!("{mt}/popular"), &[("page", page_s.as_str())])
            .await?;
        Ok(parse_paged_results(&val, mt))
    }

    pub async fn top_rated(&self, media_type: &str, page: u32) -> Result<TmdbPagedResults> {
        let mt = if media_type.trim().eq_ignore_ascii_case("tv") {
            "tv"
        } else {
            "movie"
        };
        let page_s = page.max(1).to_string();
        let val = self
            .get_json(&format!("{mt}/top_rated"), &[("page", page_s.as_str())])
            .await?;
        Ok(parse_paged_results(&val, mt))
    }

    pub async fn upcoming_movies(&self, page: u32) -> Result<TmdbPagedResults> {
        let page_s = page.max(1).to_string();
        let val = self
            .get_json("movie/upcoming", &[("page", page_s.as_str())])
            .await?;
        Ok(parse_paged_results(&val, "movie"))
    }

    pub async fn discover_movies(
        &self,
        query: &[(&str, &str)],
        page: u32,
    ) -> Result<TmdbPagedResults> {
        let page_s = page.max(1).to_string();
        let mut params = Vec::with_capacity(query.len() + 2);
        params.push(("include_adult", "false"));
        params.push(("page", page_s.as_str()));
        for (k, v) in query {
            if *k != "page" {
                params.push((*k, *v));
            }
        }
        let val = self.get_json("discover/movie", &params).await?;
        Ok(parse_paged_results(&val, "movie"))
    }

    pub async fn discover_tv(&self, query: &[(&str, &str)], page: u32) -> Result<TmdbPagedResults> {
        let page_s = page.max(1).to_string();
        let mut params = Vec::with_capacity(query.len() + 2);
        params.push(("include_adult", "false"));
        params.push(("page", page_s.as_str()));
        for (k, v) in query {
            if *k != "page" {
                params.push((*k, *v));
            }
        }
        let val = self.get_json("discover/tv", &params).await?;
        Ok(parse_paged_results(&val, "tv"))
    }

    pub async fn genres(&self, media_type: &str) -> Result<Vec<TmdbGenre>> {
        let mt = if media_type.trim().eq_ignore_ascii_case("tv") {
            "tv"
        } else {
            "movie"
        };
        let val = self.get_json(&format!("genre/{mt}/list"), &[]).await?;
        Ok(val
            .get("genres")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|g| {
                Some(TmdbGenre {
                    id: g.get("id").and_then(Value::as_u64)?,
                    name: g.get("name").and_then(Value::as_str)?.trim().to_string(),
                })
            })
            .collect())
    }

    pub async fn tv_season_detail(
        &self,
        tmdb_id: u64,
        season_number: i32,
    ) -> Result<TmdbSeasonDetail> {
        let val = self
            .get_json(&format!("tv/{tmdb_id}/season/{season_number}"), &[])
            .await?;
        let episodes = val
            .get("episodes")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|ep| {
                let episode_number = ep.get("episode_number").and_then(Value::as_i64)? as i32;
                let s_num = ep
                    .get("season_number")
                    .and_then(Value::as_i64)
                    .map(|n| n as i32)
                    .unwrap_or(season_number);
                Some(TmdbEpisodeSummary {
                    id: ep.get("id").and_then(Value::as_u64),
                    episode_number,
                    season_number: s_num,
                    name: ep
                        .get("name")
                        .and_then(Value::as_str)
                        .unwrap_or("")
                        .trim()
                        .to_string(),
                    overview: ep
                        .get("overview")
                        .and_then(Value::as_str)
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(ToOwned::to_owned),
                    air_date: ep
                        .get("air_date")
                        .and_then(Value::as_str)
                        .map(ToOwned::to_owned),
                    runtime: ep
                        .get("runtime")
                        .and_then(Value::as_u64)
                        .and_then(|r| u32::try_from(r).ok()),
                    still_url: ep
                        .get("still_path")
                        .and_then(Value::as_str)
                        .map(|p| format!("{TMDB_IMAGE_FANART_BASE}{p}")),
                    vote_average: ep.get("vote_average").and_then(Value::as_f64),
                })
            })
            .collect();
        Ok(TmdbSeasonDetail {
            tmdb_id,
            season_number: val
                .get("season_number")
                .and_then(Value::as_i64)
                .map(|n| n as i32)
                .unwrap_or(season_number),
            name: val
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string(),
            overview: val
                .get("overview")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            air_date: val
                .get("air_date")
                .and_then(Value::as_str)
                .map(ToOwned::to_owned),
            poster_url: val
                .get("poster_path")
                .and_then(Value::as_str)
                .map(|p| format!("{TMDB_IMAGE_POSTER_BASE}{p}")),
            episodes,
        })
    }

    pub async fn list_items(&self, list_id: &str, page: u32) -> Result<TmdbListDetail> {
        let clean_id = Self::validate_path_segment(list_id, "list_id")?;
        let page_s = page.max(1).to_string();
        let val = self
            .get_json(&format!("list/{clean_id}"), &[("page", page_s.as_str())])
            .await?;
        let raw_items = val
            .get("items")
            .or_else(|| val.get("results"))
            .and_then(Value::as_array)
            .cloned()
            .unwrap_or_default();
        let items = raw_items
            .iter()
            .filter_map(|row| parse_media_summary(row, "movie"))
            .collect();
        Ok(TmdbListDetail {
            id: val
                .get("id")
                .and_then(|v| {
                    v.as_str()
                        .map(ToOwned::to_owned)
                        .or_else(|| v.as_u64().map(|n| n.to_string()))
                })
                .unwrap_or_else(|| list_id.trim().to_string()),
            name: val
                .get("name")
                .and_then(Value::as_str)
                .unwrap_or("")
                .trim()
                .to_string(),
            description: val
                .get("description")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned),
            item_count: val.get("item_count").and_then(Value::as_u64).unwrap_or(0),
            page: val
                .get("page")
                .and_then(Value::as_u64)
                .unwrap_or(page as u64) as u32,
            total_pages: val.get("total_pages").and_then(Value::as_u64).unwrap_or(1) as u32,
            items,
        })
    }
}

fn parse_production_companies(val: &Value) -> Vec<TmdbProductionCompany> {
    val.get("production_companies")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|c| {
            let name = c.get("name").and_then(Value::as_str)?.trim().to_string();
            if name.is_empty() {
                return None;
            }
            Some(TmdbProductionCompany {
                id: c.get("id").and_then(Value::as_u64),
                name,
                origin_country: c
                    .get("origin_country")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned),
            })
        })
        .collect()
}

fn parse_media_summary(row: &Value, default_mt: &str) -> Option<TmdbMediaSummary> {
    let id = row.get("id").and_then(Value::as_u64)?;
    let mt = row
        .get("media_type")
        .and_then(Value::as_str)
        .unwrap_or(default_mt)
        .to_ascii_lowercase();
    let title = row
        .get("title")
        .or_else(|| row.get("name"))
        .or_else(|| row.get("original_title"))
        .or_else(|| row.get("original_name"))
        .and_then(Value::as_str)
        .unwrap_or("")
        .trim()
        .to_string();
    if title.is_empty() {
        return None;
    }
    let release_date = row
        .get("release_date")
        .or_else(|| row.get("first_air_date"))
        .and_then(Value::as_str)
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToOwned::to_owned);
    let year = release_date.as_deref().and_then(parse_year_prefix);
    let poster_url = row
        .get("poster_path")
        .and_then(Value::as_str)
        .map(|p| format!("{TMDB_IMAGE_POSTER_BASE}{p}"));
    let fanart_url = row
        .get("backdrop_path")
        .and_then(Value::as_str)
        .map(|p| format!("{TMDB_IMAGE_FANART_BASE}{p}"));
    let genre_ids = row
        .get("genre_ids")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_u64)
        .collect();
    Some(TmdbMediaSummary {
        id,
        media_type: mt,
        title,
        year,
        release_date,
        overview: row
            .get("overview")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned),
        poster_url,
        fanart_url,
        vote_average: row.get("vote_average").and_then(Value::as_f64),
        vote_count: row.get("vote_count").and_then(Value::as_u64),
        popularity: row.get("popularity").and_then(Value::as_f64),
        genre_ids,
    })
}

fn parse_paged_results(val: &Value, default_mt: &str) -> TmdbPagedResults {
    let results = val
        .get("results")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|row| parse_media_summary(row, default_mt))
        .collect();
    TmdbPagedResults {
        page: val.get("page").and_then(Value::as_u64).unwrap_or(1) as u32,
        total_pages: val.get("total_pages").and_then(Value::as_u64).unwrap_or(1) as u32,
        total_results: val
            .get("total_results")
            .and_then(Value::as_u64)
            .unwrap_or(0),
        results,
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
    let mut us_in_cinemas: Option<DateTime<Utc>> = None;
    let mut us_digital: Option<DateTime<Utc>> = None;
    let mut us_physical: Option<DateTime<Utc>> = None;
    let mut cert: Option<String> = None;
    let mut fallback_cert: Option<String> = None;

    for country in preferred {
        let is_us = country.get("iso_3166_1").and_then(Value::as_str) == Some("US");
        for rel in country
            .get("release_dates")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let rel_cert = rel
                .get("certification")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty());
            if let Some(c) = rel_cert {
                if is_us && cert.is_none() {
                    cert = Some(c.to_owned());
                } else if fallback_cert.is_none() {
                    fallback_cert = Some(c.to_owned());
                }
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
                    if is_us {
                        us_in_cinemas = Some(us_in_cinemas.map_or(dt, |cur| cur.min(dt)));
                    }
                    in_cinemas = Some(in_cinemas.map_or(dt, |cur| cur.min(dt)));
                }
                4 => {
                    if is_us {
                        us_digital = Some(us_digital.map_or(dt, |cur| cur.min(dt)));
                    }
                    digital = Some(digital.map_or(dt, |cur| cur.min(dt)));
                }
                5 => {
                    if is_us {
                        us_physical = Some(us_physical.map_or(dt, |cur| cur.min(dt)));
                    }
                    physical = Some(physical.map_or(dt, |cur| cur.min(dt)));
                }
                _ => {}
            }
        }
        if is_us
            && us_in_cinemas.is_some()
            && us_digital.is_some()
            && us_physical.is_some()
            && cert.is_some()
        {
            break;
        }
        if in_cinemas.is_some()
            && digital.is_some()
            && physical.is_some()
            && (cert.is_some() || fallback_cert.is_some())
        {
            break;
        }
    }

    let mut in_cinemas = us_in_cinemas.or(in_cinemas);
    let digital = us_digital.or(digital);
    let physical = us_physical.or(physical);
    let cert = cert.or(fallback_cert);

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

#[cfg(test)]
mod tests {
    use super::*;
    use axum::{routing::get, Json, Router};
    use serde_json::json;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use tokio::net::TcpListener;

    #[tokio::test]
    async fn tmdb_seerr_kometa_endpoints_and_128_entry_cache_work() {
        let hits = Arc::new(AtomicUsize::new(0));
        let hits_c = Arc::clone(&hits);
        let app = Router::new()
            .route(
                "/trending/all/day",
                get(move || {
                    let h = Arc::clone(&hits_c);
                    async move {
                        h.fetch_add(1, Ordering::SeqCst);
                        Json(json!({
                            "page": 1,
                            "total_pages": 2,
                            "total_results": 20,
                            "results": [{
                                "id": 101,
                                "media_type": "movie",
                                "title": "Trending Film",
                                "release_date": "2025-01-01",
                                "vote_average": 8.4,
                                "vote_count": 500,
                                "genre_ids": [28]
                            }]
                        }))
                    }
                }),
            )
            .route(
                "/genre/movie/list",
                get(|| async { Json(json!({ "genres": [{ "id": 28, "name": "Action" }] })) }),
            )
            .route(
                "/tv/55/season/2",
                get(|| async {
                    Json(json!({
                        "season_number": 2,
                        "name": "Season 2",
                        "episodes": [{ "id": 901, "episode_number": 1, "season_number": 2, "name": "Ep 1" }]
                    }))
                }),
            )
            .route(
                "/list/99",
                get(|| async {
                    Json(json!({
                        "id": 99,
                        "name": "Top List",
                        "item_count": 1,
                        "items": [{ "id": 202, "media_type": "tv", "name": "Listed Show", "first_air_date": "2024-05-01" }]
                    }))
                }),
            )
            .route(
                "/movie/101",
                get(|| async {
                    Json(json!({
                        "id": 101,
                        "title": "Trending Film",
                        "release_date": "2025-01-01",
                        "vote_average": 8.4,
                        "vote_count": 500,
                        "production_companies": [{ "id": 1, "name": "A24", "origin_country": "US" }]
                    }))
                }),
            );
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        let client = TmdbClient::new(
            reqwest::Client::new(),
            Some(&format!("http://{addr}")),
            SecretString::new("test-key"),
            Arc::new(ProviderRateLimiter::new(100, Duration::from_secs(1))),
        );

        let tr = client.trending("all", "day", 1).await.unwrap();
        assert_eq!(tr.results.len(), 1);
        assert_eq!(tr.results[0].vote_average, Some(8.4));
        // Second call hits bounded 128-entry cache without making another HTTP request.
        let _ = client.trending("all", "day", 1).await.unwrap();
        assert_eq!(hits.load(Ordering::SeqCst), 1);

        let genres = client.genres("movie").await.unwrap();
        assert_eq!(genres[0].name, "Action");

        let season = client.tv_season_detail(55, 2).await.unwrap();
        assert_eq!(season.episodes.len(), 1);
        assert_eq!(season.episodes[0].name, "Ep 1");

        let list = client.list_items("99", 1).await.unwrap();
        assert_eq!(list.items[0].title, "Listed Show");

        let det = client.movie_detail(101).await.unwrap();
        assert_eq!(det.vote_average, Some(8.4));
        assert_eq!(det.vote_count, Some(500));
        assert_eq!(det.production_companies[0].name, "A24");
    }

    #[tokio::test]
    async fn tmdb_v3_api_key_is_redacted_in_transport_errors() {
        let sentinel_key = "tmdb-test-000000000000";
        // Bind and immediately drop a loopback listener so connect fails deterministically.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let closed_addr = listener.local_addr().unwrap();
        drop(listener);

        let client = TmdbClient::new(
            monarr_kernel::HttpClientPool::shared()
                .no_redirect_lan_safe()
                .clone(),
            Some(&format!("http://{closed_addr}")),
            SecretString::new(sentinel_key),
            Arc::new(ProviderRateLimiter::new(100, Duration::from_secs(1))),
        );
        let err = client
            .verify_key()
            .await
            .expect_err("connection to closed port must fail");
        let msg = err.to_string();
        assert!(
            !msg.contains(sentinel_key),
            "TMDB v3 api_key leaked into error message: {msg}"
        );
    }
}
