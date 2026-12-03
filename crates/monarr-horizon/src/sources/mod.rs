pub mod bluray_rss;
pub mod btn;
pub mod buzz_reddit;
pub mod dvdsreleasedates;
pub mod epguides;
pub mod pogdesign;
pub mod the_numbers;
pub mod tmdb_tvdb;
pub mod tvmaze;
pub mod wikipedia;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RawSighting {
    pub source: String,
    pub source_key: String,
    pub kind: String, // "tv" | "movie"
    pub title: String,
    pub year: Option<u16>,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<u64>,
    pub tvdb_id: Option<u64>,
    pub tvmaze_id: Option<u64>,
    pub milestone: String, // episode_air | season_premiere | title_addition | theatrical | digital | streaming | physical_bluray | physical_4k
    pub premiere_kind: Option<String>, // new_series | returning_season | episode | theatrical | digital | streaming | physical_bluray | physical_4k
    pub season: Option<i32>,
    pub episode: Option<i32>,
    pub episode_title: Option<String>,
    pub observed_time_utc: Option<DateTime<Utc>>,
    pub has_exact_time: bool,
    pub network: Option<String>,
    pub genre: Option<String>,
    pub poster_url: Option<String>,
    pub backdrop_url: Option<String>,
    pub popularity_users: u32,
    pub tvmaze_weight: Option<u32>,
    pub tmdb_popularity: Option<f64>,
    pub tmdb_trending_rank: Option<u32>,
    pub rating: Option<f64>,
    pub show_type: Option<String>,
    pub language: Option<String>,
    pub series_status: Option<String>,
    pub is_streaming: bool,
    pub episode_flags: Vec<String>,
    pub air_schedule: Option<String>,
    pub is_new_series: bool,
    pub source_added_at: Option<DateTime<Utc>>,
    pub source_url: String,
    pub excerpt: Option<String>,
}

impl RawSighting {
    pub fn observation_id(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.source.as_bytes());
        hasher.update(b"|");
        hasher.update(self.source_key.as_bytes());
        hasher.update(b"|");
        hasher.update(self.milestone.as_bytes());
        hasher.update(b"|");
        hasher.update(self.season.unwrap_or(-1).to_string().as_bytes());
        hasher.update(b"|");
        hasher.update(self.episode.unwrap_or(-1).to_string().as_bytes());
        let digest = hex::encode(hasher.finalize());
        format!("obs:{}", &digest[..24])
    }

    pub fn content_hash(&self) -> String {
        let mut hasher = Sha256::new();
        hasher.update(self.title.as_bytes());
        hasher.update(b"|");
        hasher.update(
            self.observed_time_utc
                .map(|d| d.to_rfc3339())
                .unwrap_or_default()
                .as_bytes(),
        );
        hasher.update(b"|");
        hasher.update(self.episode_title.as_deref().unwrap_or("").as_bytes());
        hasher.update(b"|");
        hasher.update(self.excerpt.as_deref().unwrap_or("").as_bytes());
        hex::encode(hasher.finalize())[..24].to_string()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EpguidesEntry {
    pub title: String,
    pub normalized_title: String,
    pub tvmaze_id: Option<u64>,
    pub network: Option<String>,
    pub country: Option<String>,
    pub on_hiatus: bool,
}

#[derive(Debug, Default)]
pub struct SourceBatchResult {
    pub source: String,
    pub sightings: Vec<RawSighting>,
    pub epguides_entries: Vec<EpguidesEntry>,
    pub etag: Option<String>,
    pub last_modified: Option<String>,
    pub not_modified: bool,
    pub http_fetched: bool,
}
