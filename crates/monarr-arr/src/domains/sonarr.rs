use crate::{sanitize_path_segment, ArrEcosystemRegistry};
use chrono::{DateTime, Duration, NaiveDate, Utc};
use monarr_core::{
    ArrCatalogDomain, ArrModuleMeta, CatalogItem, CatalogNode, CatalogNodeKind, DomainScoreResult,
    ExternalIdRef, ExternalIdScheme, MediaKind, ModuleId, NodeStatus, ReleaseCandidate,
    ReleaseGateStatus, SearchQuery,
};
use monarr_db::{MediaFileEntry, SceneMappingRow};
use monarr_scoring::{
    build_sonarr_episode_path, canonical_title_matches, compare_decisions_descending,
    evaluate_download_decision, evaluate_release, normalize_search_title, parse_episode_title,
    ArrQualityProfile, ComparableDecision, CustomFormat, DecisionEvaluationInput, DelayProfile,
    DomainDecisionContext, DownloadDecision, ExistingMediaSnapshot, IndexerFlags,
    ParsedEpisodeInfo, ProperDownloadTypes, QualityProfile, ReleaseProfile, SonarrNamingConfig,
    SonarrRenameContext,
};
use serde::{Deserialize, Serialize};
use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};

/// Upstream Sonarr `SeriesTypes`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeriesType {
    #[default]
    Standard,
    Daily,
    Anime,
}

impl SeriesType {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "daily" => Self::Daily,
            "anime" => Self::Anime,
            _ => Self::Standard,
        }
    }
}

/// Upstream Sonarr `SeriesStatusType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SeriesStatus {
    #[default]
    Continuing,
    Ended,
    Upcoming,
    Deleted,
}

impl SeriesStatus {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "ended" => Self::Ended,
            "upcoming" => Self::Upcoming,
            "deleted" => Self::Deleted,
            _ => Self::Continuing,
        }
    }
}

/// Upstream Sonarr `MonitorTypes` (`EpisodeMonitoredService.cs`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MonitorType {
    #[default]
    All,
    Future,
    Missing,
    Existing,
    FirstSeason,
    LastSeason,
    Pilot,
    Recent,
    MonitorSpecials,
    UnmonitorSpecials,
    None,
    Skip,
}

impl MonitorType {
    pub fn parse(s: &str) -> Self {
        match s
            .trim()
            .to_ascii_lowercase()
            .replace(['-', '_'], "")
            .as_str()
        {
            "future" => Self::Future,
            "missing" => Self::Missing,
            "existing" => Self::Existing,
            "firstseason" => Self::FirstSeason,
            "lastseason" | "latestseason" => Self::LastSeason,
            "pilot" => Self::Pilot,
            "recent" => Self::Recent,
            "monitorspecials" => Self::MonitorSpecials,
            "unmonitorspecials" => Self::UnmonitorSpecials,
            "none" => Self::None,
            "skip" => Self::Skip,
            _ => Self::All,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum NewItemMonitorType {
    #[default]
    All,
    None,
}

/// Typed Sonarr series metadata stored inside `CatalogItem.metadata_json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SonarrSeriesMeta {
    #[serde(default, alias = "tvdbId")]
    pub tvdb_id: Option<u64>,
    #[serde(default, alias = "imdbId")]
    pub imdb_id: Option<String>,
    #[serde(default, alias = "tmdbId")]
    pub tmdb_id: Option<u64>,
    #[serde(default, alias = "tvmazeId")]
    pub tvmaze_id: Option<u64>,
    #[serde(default, alias = "seriesType")]
    pub series_type: SeriesType,
    #[serde(default, alias = "seriesStatus")]
    pub series_status: SeriesStatus,
    #[serde(default = "default_true", alias = "seasonFolder")]
    pub season_folder: bool,
    #[serde(default, alias = "useSceneNumbering")]
    pub use_scene_numbering: bool,
    #[serde(default)]
    pub runtime: u32,
    #[serde(default)]
    pub network: Option<String>,
    #[serde(default)]
    pub certification: Option<String>,
    #[serde(default)]
    pub overview: Option<String>,
    #[serde(default, alias = "posterUrl")]
    pub poster_url: Option<String>,
    #[serde(default, alias = "fanartUrl")]
    pub fanart_url: Option<String>,
    #[serde(default)]
    pub genres: Vec<String>,
    #[serde(default, alias = "monitorNewItems")]
    pub monitor_new_items: NewItemMonitorType,
    #[serde(default, alias = "monitorSpecials")]
    pub monitor_specials: bool,
    #[serde(default, alias = "originalLanguage")]
    pub original_language: Option<monarr_scoring::Language>,
}

fn default_true() -> bool {
    true
}

impl SonarrSeriesMeta {
    pub fn from_catalog_item(item: &CatalogItem) -> Self {
        let obj = item.metadata_json.as_object();
        let mut meta =
            serde_json::from_value::<Self>(item.metadata_json.clone()).unwrap_or_else(|_| {
                let mut m = Self {
                    season_folder: true,
                    ..Default::default()
                };
                if let Some(map) = obj {
                    m.tvdb_id = map
                        .get("tvdb_id")
                        .or_else(|| map.get("tvdbId"))
                        .and_then(|v| v.as_u64());
                    m.tmdb_id = map
                        .get("tmdb_id")
                        .or_else(|| map.get("tmdbId"))
                        .and_then(|v| v.as_u64());
                    m.tvmaze_id = map
                        .get("tvmaze_id")
                        .or_else(|| map.get("tvmazeId"))
                        .and_then(|v| v.as_u64());
                    m.imdb_id = map
                        .get("imdb_id")
                        .or_else(|| map.get("imdbId"))
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned);
                    m.season_folder = map
                        .get("season_folder")
                        .or_else(|| map.get("seasonFolder"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(true);
                    m.use_scene_numbering = map
                        .get("use_scene_numbering")
                        .or_else(|| map.get("useSceneNumbering"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    m.monitor_specials = map
                        .get("monitor_specials")
                        .or_else(|| map.get("monitorSpecials"))
                        .and_then(|v| v.as_bool())
                        .unwrap_or(false);
                    m.network = map
                        .get("network")
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned);
                    m.certification = map
                        .get("certification")
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned);
                    m.overview = map
                        .get("overview")
                        .and_then(|v| v.as_str())
                        .map(ToOwned::to_owned);
                    m.original_language = map
                        .get("original_language")
                        .or_else(|| map.get("originalLanguage"))
                        .and_then(|v| v.as_str())
                        .map(monarr_scoring::Language::from_name);
                }
                m
            });
        if meta.series_type == SeriesType::Standard {
            if let Some(st) = obj
                .and_then(|m| m.get("series_type").or_else(|| m.get("seriesType")))
                .and_then(|v| v.as_str())
            {
                meta.series_type = SeriesType::parse(st);
            }
        }
        if meta.runtime == 0 {
            if let Some(rt) = obj.and_then(|m| m.get("runtime")).and_then(|v| v.as_u64()) {
                meta.runtime = rt as u32;
            }
        }
        if meta.original_language.is_none() {
            if let Some(lang) = obj
                .and_then(|m| {
                    m.get("original_language")
                        .or_else(|| m.get("originalLanguage"))
                })
                .and_then(|v| v.as_str())
            {
                meta.original_language = Some(monarr_scoring::Language::from_name(lang));
            }
        }
        meta
    }
}

/// Typed Sonarr episode metadata stored inside `CatalogNode.domain_meta`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct SonarrEpisodeMeta {
    #[serde(default)]
    pub tvdb_id: Option<u64>,
    #[serde(default)]
    pub absolute_episode_number: Option<i32>,
    #[serde(default)]
    pub scene_season_number: Option<i32>,
    #[serde(default)]
    pub scene_episode_number: Option<i32>,
    #[serde(default)]
    pub scene_absolute_episode_number: Option<i32>,
    #[serde(default)]
    pub finale_type: Option<String>,
    #[serde(default)]
    pub overview: Option<String>,
    #[serde(default)]
    pub runtime: u32,
    #[serde(default)]
    pub episode_file_id: Option<String>,
    #[serde(default)]
    pub special_type: Option<String>,
    #[serde(default)]
    pub airs_before_season: Option<i32>,
    #[serde(default)]
    pub airs_before_episode: Option<i32>,
    #[serde(default)]
    pub tvmaze_episode_id: Option<u64>,
}

impl SonarrEpisodeMeta {
    pub fn from_node(node: &CatalogNode) -> Self {
        serde_json::from_value::<Self>(node.domain_meta.clone()).unwrap_or_default()
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeasonStats {
    pub season_number: i32,
    pub episode_count: usize,
    pub available_count: usize,
    pub monitored_count: usize,
    pub total_size_bytes: u64,
    pub percent_complete: f64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SeriesStats {
    pub season_count: usize,
    pub episode_count: usize,
    pub episode_file_count: usize,
    pub monitored_count: usize,
    pub total_size_bytes: u64,
    pub percent_of_episodes: f64,
    pub seasons: Vec<SeasonStats>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RenamePreviewItem {
    pub media_file_id: String,
    pub current_path: PathBuf,
    pub proposed_path: PathBuf,
    pub safe_to_rename: bool,
    pub block_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SonarrCandidateDecision {
    pub candidate: ReleaseCandidate,
    pub decision: DownloadDecision,
    pub title_matched: bool,
    pub target_node_ids: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum TvHuntTarget {
    SeasonPack {
        season_number: i32,
        season_node_id: Option<String>,
        episode_node_ids: Vec<String>,
    },
    Episode {
        node_id: String,
        season_number: i32,
        episode_number: i32,
    },
}

pub struct SonarrDomain;

impl SonarrDomain {
    /// Build canonical Season -> Episode `CatalogNode` tree for a series.
    pub fn build_season_nodes(
        catalog_item_id: &str,
        season_number: i32,
        episodes: &[(i32, String, Option<DateTime<Utc>>)],
        monitored: bool,
    ) -> Vec<CatalogNode> {
        let now = Utc::now();
        let season_id = format!("{catalog_item_id}:s{season_number:02}");
        let mut out = vec![CatalogNode {
            id: season_id.clone(),
            catalog_item_id: catalog_item_id.to_string(),
            parent_node_id: None,
            node_kind: if season_number == 0 {
                CatalogNodeKind::Special
            } else {
                CatalogNodeKind::Season
            },
            index_number: Some(season_number),
            secondary_index: None,
            title: if season_number == 0 {
                "Specials".to_string()
            } else {
                format!("Season {season_number:02}")
            },
            monitored,
            air_or_release_at: None,
            status: if monitored {
                NodeStatus::Wanted
            } else {
                NodeStatus::Unmonitored
            },
            cutoff_met: false,
            domain_meta: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        }];
        for (ep_num, ep_title, aired) in episodes {
            out.push(CatalogNode {
                id: format!("{catalog_item_id}:s{season_number:02}e{ep_num:02}"),
                catalog_item_id: catalog_item_id.to_string(),
                parent_node_id: Some(season_id.clone()),
                node_kind: CatalogNodeKind::Episode,
                index_number: Some(season_number),
                secondary_index: Some(*ep_num),
                title: ep_title.clone(),
                monitored,
                air_or_release_at: *aired,
                status: if monitored {
                    NodeStatus::Wanted
                } else {
                    NodeStatus::Unmonitored
                },
                cutoff_met: false,
                domain_meta: serde_json::json!({}),
                created_at: now,
                updated_at: now,
            });
        }
        out
    }

    /// Mirrors Sonarr `EpisodeMonitoredService.SetEpisodeMonitoredStatus` across Season & Episode nodes.
    pub fn apply_monitor_type(
        nodes: &mut [CatalogNode],
        monitor: MonitorType,
        series_status: SeriesStatus,
        now: DateTime<Utc>,
    ) {
        if monitor == MonitorType::Skip {
            return;
        }
        let first_season = nodes
            .iter()
            .filter_map(|n| n.index_number)
            .filter(|&s| s > 0)
            .min()
            .unwrap_or(1);
        let last_season = nodes
            .iter()
            .filter_map(|n| n.index_number)
            .filter(|&s| s > 0)
            .max()
            .unwrap_or(1);
        let first_ep_in_first = nodes
            .iter()
            .filter(|n| {
                n.node_kind == CatalogNodeKind::Episode && n.index_number == Some(first_season)
            })
            .filter_map(|n| n.secondary_index)
            .min()
            .unwrap_or(1);
        let recent_cutoff = now - Duration::days(90);

        let mut monitored_seasons: HashSet<i32> = HashSet::new();
        for node in nodes.iter_mut() {
            if node.node_kind != CatalogNodeKind::Episode {
                continue;
            }
            let s = node.index_number.unwrap_or(0);
            let e = node.secondary_index.unwrap_or(0);
            let has_file = node.status == NodeStatus::Available;
            let aired = node.air_or_release_at;
            let new_monitored = match monitor {
                MonitorType::All => true,
                MonitorType::None => false,
                MonitorType::Future => {
                    if s == 0 {
                        aired.is_some_and(|dt| dt > now)
                    } else {
                        aired.is_none_or(|dt| dt > now)
                    }
                }
                MonitorType::Missing => !has_file,
                MonitorType::Existing => has_file,
                MonitorType::FirstSeason => s == first_season,
                MonitorType::LastSeason => s == last_season,
                MonitorType::Pilot => s == first_season && e == first_ep_in_first,
                MonitorType::Recent => aired.is_none_or(|dt| dt >= recent_cutoff) && s > 0,
                MonitorType::MonitorSpecials => {
                    if s == 0 {
                        true
                    } else {
                        node.monitored
                    }
                }
                MonitorType::UnmonitorSpecials => {
                    if s == 0 {
                        false
                    } else {
                        node.monitored
                    }
                }
                MonitorType::Skip => node.monitored,
            };
            node.monitored = new_monitored;
            if new_monitored {
                monitored_seasons.insert(s);
            }
            if !new_monitored && node.status == NodeStatus::Wanted {
                node.status = NodeStatus::Unmonitored;
            } else if new_monitored && node.status == NodeStatus::Unmonitored {
                node.status = NodeStatus::Wanted;
            }
            node.updated_at = now;
        }

        for node in nodes.iter_mut() {
            if !matches!(
                node.node_kind,
                CatalogNodeKind::Season | CatalogNodeKind::Special
            ) {
                continue;
            }
            let s = node.index_number.unwrap_or(0);
            let mon = if s > 0
                && s == last_season
                && (monitor == MonitorType::All
                    || (monitor == MonitorType::Future
                        && matches!(
                            series_status,
                            SeriesStatus::Continuing | SeriesStatus::Upcoming
                        )))
            {
                true
            } else if s == first_season && monitor == MonitorType::Pilot {
                false
            } else {
                monitored_seasons.contains(&s)
            };
            node.monitored = mon;
            if node.status != NodeStatus::Available {
                node.status = if mon {
                    NodeStatus::Wanted
                } else {
                    NodeStatus::Unmonitored
                };
            }
            node.updated_at = now;
        }
    }

    /// The provider's local air date. An evening broadcast in the Americas falls on the
    /// next day in UTC. Rows without the stored date fall back to the UTC one.
    pub fn episode_air_date(node: &CatalogNode) -> Option<NaiveDate> {
        node.domain_meta
            .get("air_date")
            .and_then(|v| v.as_str())
            .and_then(|d| NaiveDate::parse_from_str(d, "%Y-%m-%d").ok())
            .or_else(|| node.air_or_release_at.map(|dt| dt.date_naive()))
    }

    /// Build domain-accurate Sonarr search queries (Standard SxxExx / Season, Daily YYYY-MM-DD,
    /// Anime absolute/scene, plus SceneMapping search title overrides).
    pub fn build_sonarr_search_queries(
        item: &CatalogItem,
        node: Option<&CatalogNode>,
        ids: &[ExternalIdRef],
        scene_mappings: &[SceneMappingRow],
    ) -> Vec<SearchQuery> {
        let meta = SonarrSeriesMeta::from_catalog_item(item);
        let tvdb_id = ids
            .iter()
            .find(|e| e.scheme == ExternalIdScheme::Tvdb)
            .and_then(|e| e.value.parse::<u64>().ok())
            .or(meta.tvdb_id);
        let imdb_id = ids
            .iter()
            .find(|e| e.scheme == ExternalIdScheme::Imdb)
            .map(|e| e.value.clone())
            .or_else(|| meta.imdb_id.clone())
            .or_else(|| {
                item.external_id
                    .as_ref()
                    .filter(|s| s.starts_with("tt"))
                    .cloned()
            });

        let (season, episode, ep_meta) = match node {
            Some(n) if n.node_kind == CatalogNodeKind::Episode => (
                n.index_number.map(|v| v.max(0) as u32),
                n.secondary_index.map(|v| v.max(0) as u32),
                Some(SonarrEpisodeMeta::from_node(n)),
            ),
            Some(n)
                if matches!(
                    n.node_kind,
                    CatalogNodeKind::Season | CatalogNodeKind::Special
                ) =>
            {
                (n.index_number.map(|v| v.max(0) as u32), None, None)
            }
            _ => (None, None, None),
        };

        let mut search_titles = vec![item.title.clone()];
        if let Some(tid) = tvdb_id {
            for sm in scene_mappings {
                if sm.tvdb_id == tid
                    && !sm.search_term.trim().is_empty()
                    && !search_titles
                        .iter()
                        .any(|t| t.eq_ignore_ascii_case(&sm.search_term))
                {
                    search_titles.push(sm.search_term.clone());
                }
            }
        }

        let cats = if meta.series_type == SeriesType::Anime {
            vec![5070, 5000]
        } else {
            vec![5000, 5030, 5040]
        };

        let is_season_pack = node.is_some_and(|n| {
            matches!(
                n.node_kind,
                CatalogNodeKind::Season | CatalogNodeKind::Special
            )
        });
        let daily_air_date = if meta.series_type == SeriesType::Daily {
            node.and_then(Self::episode_air_date)
        } else {
            None
        };
        let anime_abs = if meta.series_type == SeriesType::Anime {
            ep_meta
                .as_ref()
                .and_then(|m| {
                    m.scene_absolute_episode_number
                        .or(m.absolute_episode_number)
                })
                .or_else(|| {
                    node.and_then(|n| n.domain_meta.get("absolute"))
                        .and_then(|v| v.as_i64())
                        .map(|v| v as i32)
                })
                .filter(|&v| v > 0)
                .map(|v| v as u32)
        } else {
            None
        };

        let mut queries = Vec::new();
        let emitted_id_query = tvdb_id.is_some() && meta.series_type != SeriesType::Daily;
        if emitted_id_query {
            // Canonical Torznab ID lookup first (matches upstream Sonarr against BTN/Prowlarr).
            queries.push(SearchQuery {
                text: None,
                kind: Some(MediaKind::Tv),
                imdb_id: None,
                tvdb_id,
                season,
                episode,
                categories: cats.clone(),
                air_date: daily_air_date,
                absolute_episode: anime_abs,
                season_pack: if is_season_pack { Some(true) } else { None },
                ..Default::default()
            });
        }
        for title in &search_titles {
            let text = match meta.series_type {
                SeriesType::Daily => {
                    if let Some(date) = daily_air_date {
                        format!("{title} {date}")
                    } else if let (Some(s), Some(e)) = (season, episode) {
                        format!("{title} S{s:02}E{e:02}")
                    } else {
                        title.clone()
                    }
                }
                SeriesType::Anime => {
                    if let Some(abs) = anime_abs {
                        format!("{title} {abs:02}")
                    } else if let (Some(s), Some(e)) = (season, episode) {
                        format!("{title} S{s:02}E{e:02}")
                    } else {
                        title.clone()
                    }
                }
                SeriesType::Standard => match (season, episode) {
                    (Some(s), Some(e)) => format!("{title} S{s:02}E{e:02}"),
                    (Some(s), None) => format!("{title} S{s:02}"),
                    _ => title.clone(),
                },
            };

            queries.push(SearchQuery {
                text: Some(text),
                kind: Some(MediaKind::Tv),
                imdb_id: if emitted_id_query {
                    None
                } else {
                    imdb_id.clone()
                },
                tvdb_id: if emitted_id_query { None } else { tvdb_id },
                season: if emitted_id_query { None } else { season },
                episode: if emitted_id_query { None } else { episode },
                categories: cats.clone(),
                air_date: daily_air_date,
                absolute_episode: anime_abs,
                season_pack: if is_season_pack { Some(true) } else { None },
                ..Default::default()
            });
        }
        queries
    }

    fn numbered_episodes<'a>(
        season: i32,
        numbers: &[i32],
        nodes: &'a [CatalogNode],
    ) -> Option<Vec<&'a CatalogNode>> {
        let mut seen = HashSet::new();
        numbers
            .iter()
            .map(|number| {
                let mut matches = nodes.iter().filter(|n| {
                    n.node_kind == CatalogNodeKind::Episode
                        && n.index_number == Some(season)
                        && n.secondary_index == Some(*number)
                });
                let node = matches.next()?;
                (matches.next().is_none() && seen.insert(&node.id)).then_some(node)
            })
            .collect()
    }

    fn scene_episodes<'a>(
        season: i32,
        numbers: &[i32],
        nodes: &[&'a CatalogNode],
    ) -> Option<Vec<&'a CatalogNode>> {
        let mut groups: HashMap<i32, Vec<&CatalogNode>> = HashMap::new();
        for &node in nodes {
            let meta = SonarrEpisodeMeta::from_node(node);
            if meta.scene_season_number == Some(season) {
                if let Some(n) = meta.scene_episode_number.filter(|n| numbers.contains(n)) {
                    groups.entry(n).or_default().push(node);
                }
            }
        }
        let mut episodes = Vec::new();
        for number in numbers {
            let mut group = groups.remove(number)?;
            group.sort_by_key(|n| (n.index_number, n.secondary_index));
            episodes.extend(group);
        }
        Some(episodes)
    }

    /// Keep word boundaries while tolerating release-name punctuation and missing apostrophes.
    pub fn episode_title_words(text: &str) -> String {
        text.to_lowercase()
            .replace(['\'', '’'], "")
            .replace('&', " and ")
            .split(|c: char| !c.is_alphanumeric())
            .filter(|word| !word.is_empty())
            .collect::<Vec<_>>()
            .join(" ")
    }

    /// `Part.1` after an episode number is the story title only if the catalog says so.
    fn is_titled_part(parsed: &ParsedEpisodeInfo, episode: &CatalogNode) -> bool {
        let title = Self::episode_title_words(&episode.title);
        let mut words = title.split(' ');
        if !matches!(words.next(), Some("part" | "pt")) {
            return false;
        }
        let number = match words.next() {
            Some("1" | "one" | "i") => 1,
            Some("2" | "two" | "ii") => 2,
            Some("3" | "three" | "iii") => 3,
            Some("4" | "four" | "iv") => 4,
            _ => return false,
        };
        parsed.split_part_number() == Some(number)
    }

    fn episode_titles_match(parsed: &ParsedEpisodeInfo, episodes: &[&CatalogNode]) -> bool {
        let Some(suffix) = parsed.multi_episode_suffix() else {
            return false;
        };
        let normalized = Self::episode_title_words(suffix);
        let mut rest = normalized.as_str();
        for episode in episodes {
            let title = Self::episode_title_words(&episode.title);
            let Some(after) = rest.strip_prefix(&title) else {
                return false;
            };
            if title.is_empty() || !(after.is_empty() || after.starts_with(' ')) {
                return false;
            }
            rest = after.trim_start();
        }
        // Do not take a prefix of a longer list of story titles as an exact match.
        const MEDIA_TAGS: &[&str] = &[
            "mkv", "mp4", "avi", "m4v", "480p", "576p", "720p", "1080p", "1080i", "2160p", "web",
            "webdl", "webrip", "bluray", "hdtv", "dsnp", "amzn", "nf", "atvp", "hulu", "repack",
            "proper",
        ];
        rest.split_whitespace()
            .next()
            .is_none_or(|word| MEDIA_TAGS.contains(&word))
    }

    /// Strong evidence for relinking an existing file: all literal season and episode
    /// numbers must be unique, present and corroborated by the corresponding story titles.
    pub fn explicit_episode_ids_with_titles(
        parsed: &ParsedEpisodeInfo,
        nodes: &[CatalogNode],
    ) -> Option<Vec<String>> {
        let [season] = parsed.season_numbers.as_slice() else {
            return None;
        };
        if parsed.episode_numbers.len() < 2 {
            return None;
        }
        let episodes = Self::numbered_episodes(*season, &parsed.episode_numbers, nodes)?;
        Self::episode_titles_match(parsed, &episodes)
            .then(|| episodes.iter().map(|n| n.id.clone()).collect())
    }

    /// Map a parsed TV release/filename to exact Episode `CatalogNode` IDs using SxxExx,
    /// daily `air_date`, anime absolute numbering, or `SceneMapping` overrides.
    pub fn resolve_file_to_episodes(
        parsed: &monarr_scoring::ParsedEpisodeInfo,
        nodes: &[CatalogNode],
        scene_mappings: &[SceneMappingRow],
        use_scene_numbering: bool,
    ) -> Vec<String> {
        let ep_nodes: Vec<&CatalogNode> = nodes
            .iter()
            .filter(|n| n.node_kind == CatalogNodeKind::Episode)
            .collect();
        let mut matched = Vec::new();

        // 1. Daily episode matching via YYYY-MM-DD air date
        if let Some(ref ad) = parsed.air_date {
            if let Ok(nd) = NaiveDate::parse_from_str(ad, "%Y-%m-%d") {
                for n in &ep_nodes {
                    if Self::episode_air_date(n) == Some(nd) {
                        matched.push(n.id.clone());
                    }
                }
                if !matched.is_empty() {
                    return matched;
                }
            }
        }

        // 2. Scene / Standard SxxExx matching
        let mut seen = HashSet::new();
        if !parsed.season_numbers.is_empty() {
            let s_raw = parsed.season_numbers[0];
            let mapped_season = if use_scene_numbering {
                scene_mappings
                    .iter()
                    .find(|sm| sm.scene_season_number == Some(s_raw))
                    .and_then(|sm| sm.season_number)
                    .unwrap_or(s_raw)
            } else {
                s_raw
            };

            if !parsed.episode_numbers.is_empty() {
                // Resolve a multi-episode token in one numbering system. Mixing a
                // scene hit and a fallback for each individual E can silently claim
                // unrelated episodes, or just part of a release.
                let numbers = &parsed.episode_numbers;
                let standard = Self::numbered_episodes(mapped_season, numbers, nodes);
                let scene = if use_scene_numbering {
                    Self::scene_episodes(s_raw, numbers, &ep_nodes)
                } else {
                    None
                };
                let episodes = match (standard, scene) {
                    (Some(standard), Some(scene)) if numbers.len() > 1 => {
                        // A single scene episode can contain several numbered stories.
                        // Explicit E01E02 already names both. Expand it again only when
                        // the release actually names the larger scene set.
                        if Self::episode_titles_match(parsed, &scene) {
                            scene
                        } else if scene.len() > numbers.len()
                            || Self::episode_titles_match(parsed, &standard)
                        {
                            standard
                        } else {
                            scene
                        }
                    }
                    (_, Some(scene)) => scene,
                    (Some(standard), None) => standard,
                    (None, None) => return Vec::new(),
                };
                return episodes.iter().map(|n| n.id.clone()).collect();
            } else if parsed.full_season && !parsed.is_partial_season {
                let target_seasons: Vec<i32> = parsed
                    .season_numbers
                    .iter()
                    .map(|&s| {
                        if use_scene_numbering {
                            scene_mappings
                                .iter()
                                .find(|sm| sm.scene_season_number == Some(s))
                                .and_then(|sm| sm.season_number)
                                .unwrap_or(s)
                        } else {
                            s
                        }
                    })
                    .collect();
                for n in &ep_nodes {
                    if n.index_number.is_some_and(|s| target_seasons.contains(&s))
                        && seen.insert(n.id.clone())
                    {
                        matched.push(n.id.clone());
                    }
                }
                if !matched.is_empty() {
                    return matched;
                }
            }
        }

        // 3. Anime absolute numbering matching
        if !parsed.absolute_episode_numbers.is_empty() {
            for abs in &parsed.absolute_episode_numbers {
                for n in &ep_nodes {
                    let em = SonarrEpisodeMeta::from_node(n);
                    let legacy_abs = n
                        .domain_meta
                        .get("absolute")
                        .and_then(|v| v.as_i64())
                        .map(|v| v as i32);
                    if (em.absolute_episode_number == Some(*abs)
                        || (use_scene_numbering && em.scene_absolute_episode_number == Some(*abs))
                        || legacy_abs == Some(*abs))
                        && seen.insert(n.id.clone())
                    {
                        matched.push(n.id.clone());
                    }
                }
            }
        }

        matched
    }

    /// Extract an explicit 4-digit series premiere year (`1900..=2100`) from the parsed
    /// TV series prefix without confusing resolutions (`1080p`/`2160p`), codecs (`x264`/`x265`),
    /// leading title-year shows (`1923`), or daily episode air dates (`2024.10.15`).
    pub fn extract_series_release_year(parsed: &ParsedEpisodeInfo) -> Option<u16> {
        let tokens: Vec<&str> = parsed.series_title.split_whitespace().collect();
        if tokens.len() <= 1 {
            return None;
        }
        let air_year = parsed
            .air_date
            .as_deref()
            .and_then(|d| d.get(..4))
            .and_then(|y| y.parse::<u16>().ok());
        let mut idx = tokens.len();
        while idx > 1 {
            idx -= 1;
            let trimmed = tokens[idx].trim_matches(|c| matches!(c, '(' | ')' | '[' | ']' | ','));
            if trimmed.len() == 4 && trimmed.chars().all(|c| c.is_ascii_digit()) {
                if let Ok(year) = trimmed.parse::<u16>() {
                    if (1900..=2100).contains(&year) {
                        if air_year == Some(year)
                            && parsed.release_title.contains(&format!("{year}."))
                            && idx + 2 < tokens.len()
                        {
                            continue;
                        }
                        return Some(year);
                    }
                }
            }
        }
        None
    }

    /// Match a parsed TV release against a catalog series, disambiguating remakes when both
    /// `item.year` (`1900..=2100`) and a distinct release premiere year (`1900..=2100`) exist.
    pub fn title_matches_series(
        parsed: &ParsedEpisodeInfo,
        cand_tvdb: Option<u64>,
        item: &CatalogItem,
        meta: &SonarrSeriesMeta,
        alt_titles: &[String],
    ) -> bool {
        if let (Some(a), Some(b)) = (cand_tvdb, meta.tvdb_id) {
            return a == b;
        }
        let title_ok = canonical_title_matches(&parsed.series_title, &item.title, alt_titles)
            || canonical_title_matches(&parsed.clean_series_title, &item.title, alt_titles);
        if !title_ok {
            return false;
        }
        if let (Some(series_year), Some(release_year)) = (
            item.year.filter(|&y| (1900..=2100).contains(&y)),
            Self::extract_series_release_year(parsed),
        ) {
            let ry_str = release_year.to_string();
            let year_in_title = std::iter::once(item.title.as_str())
                .chain(alt_titles.iter().map(String::as_str))
                .any(|t| {
                    t.split(|c: char| !c.is_ascii_alphanumeric())
                        .any(|tok| tok == ry_str)
                });
            if !year_in_title && (release_year as i32 - series_year as i32).abs() > 1 {
                return false;
            }
        }
        true
    }

    fn candidate_matches_series(
        parsed: &ParsedEpisodeInfo,
        candidate: &ReleaseCandidate,
        item: &CatalogItem,
        meta: &SonarrSeriesMeta,
        alt_titles: &[String],
    ) -> bool {
        // A broad series query may also return related shows. A query ID is
        // not independent evidence of the identity of each individual result.
        let scoped = ["btn_inferred_tvdb", "btn_series_fallback"]
            .iter()
            .any(|&key| candidate.extra.get(key).is_some_and(|v| v == "true"));
        if !scoped {
            return Self::title_matches_series(parsed, candidate.tvdb_id, item, meta, alt_titles);
        }
        if candidate
            .tvdb_id
            .zip(meta.tvdb_id)
            .is_some_and(|(a, b)| a != b)
        {
            return false;
        }
        if let Some(series) = candidate.extra.get("btn_series") {
            if !canonical_title_matches(series, &item.title, alt_titles) {
                // A structured "Brand's Title" can corroborate "Brands.Title".
                // Never strip arbitrary first words from untrusted release names.
                let Some((brand, title)) = series.trim().split_once(char::is_whitespace) else {
                    return false;
                };
                if !(brand.ends_with("'s") || brand.ends_with("’s"))
                    || !canonical_title_matches(title, &item.title, alt_titles)
                {
                    return false;
                }
                let mut aliases = alt_titles.to_vec();
                aliases.push(series.clone());
                return Self::title_matches_series(parsed, None, item, meta, &aliases);
            }
        }
        Self::title_matches_series(parsed, None, item, meta, alt_titles)
    }

    /// Evaluate and rank candidate releases against the full Sonarr Decision Engine.
    #[allow(clippy::too_many_arguments)]
    pub fn evaluate_sonarr_candidates(
        item: &CatalogItem,
        nodes: &[CatalogNode],
        target_node: Option<&CatalogNode>,
        candidates: &[ReleaseCandidate],
        profile: &ArrQualityProfile,
        custom_formats: &[CustomFormat],
        delay_profile: &DelayProfile,
        release_profiles: &[ReleaseProfile],
        scene_mappings: &[SceneMappingRow],
        item_tags: &[String],
        blocklisted_hashes: &HashSet<String>,
        blocklisted_titles: &HashSet<String>,
        existing_by_node: &HashMap<String, ExistingMediaSnapshot>,
        queue_by_node: &HashMap<String, ExistingMediaSnapshot>,
        user_invoked_search: bool,
    ) -> Vec<SonarrCandidateDecision> {
        let meta = SonarrSeriesMeta::from_catalog_item(item);
        let is_anime = meta.series_type == SeriesType::Anime;
        let series_scene_mappings: Vec<SceneMappingRow> = meta
            .tvdb_id
            .map(|tid| {
                scene_mappings
                    .iter()
                    .filter(|sm| sm.tvdb_id == tid)
                    .cloned()
                    .collect()
            })
            .unwrap_or_default();
        let alt_titles: Vec<String> = series_scene_mappings
            .iter()
            .map(|sm| sm.parse_term.clone())
            .collect();

        let rules = monarr_scoring::DecisionRules::new(
            profile,
            custom_formats,
            delay_profile,
            release_profiles,
        );
        let now = Utc::now();
        let mut evaluated: Vec<SonarrCandidateDecision> = candidates
            .iter()
            .map(|cand| {
                let parsed = parse_episode_title(&cand.title);
                let title_matched =
                    Self::candidate_matches_series(&parsed, cand, item, &meta, &alt_titles);

                let resolved_ids = Self::resolve_file_to_episodes(
                    &parsed,
                    nodes,
                    &series_scene_mappings,
                    meta.use_scene_numbering,
                );
                // An explicit search scope constrains a result. It cannot prove a match.
                let target_ids = resolved_ids;
                let scope_ok = !target_ids.is_empty()
                    && target_node.is_none_or(|target| match target.node_kind {
                        CatalogNodeKind::Episode => target_ids.contains(&target.id),
                        CatalogNodeKind::Season | CatalogNodeKind::Special => {
                            target_ids.iter().any(|id| {
                                nodes
                                    .iter()
                                    .any(|n| n.id == *id && n.index_number == target.index_number)
                            })
                        }
                        _ => true,
                    });
                let mut runtimes = Vec::new();
                let mut air_dates = Vec::new();
                let mut existing_disk = Vec::new();
                let mut existing_queue = Vec::new();

                for nid in &target_ids {
                    if let Some(n) = nodes.iter().find(|n| &n.id == nid) {
                        let em = SonarrEpisodeMeta::from_node(n);
                        let rt = if em.runtime > 0 {
                            em.runtime
                        } else {
                            meta.runtime
                        };
                        runtimes.push(rt);
                        air_dates.push(n.air_or_release_at);
                    }
                    if let Some(ex) = existing_by_node.get(nid) {
                        existing_disk.push(ex.clone());
                    }
                    if let Some(q) = queue_by_node.get(nid) {
                        existing_queue.push(q.clone());
                    }
                }
                if runtimes.is_empty() {
                    runtimes.push(meta.runtime);
                }

                let allow_split_episode = matches!(target_ids.as_slice(), [id] if nodes
                    .iter()
                    .any(|n| n.id == *id && Self::is_titled_part(&parsed, n)));

                let is_bl = cand
                    .info_hash
                    .as_ref()
                    .is_some_and(|h| blocklisted_hashes.contains(&h.to_ascii_lowercase()))
                    || blocklisted_titles.contains(&cand.title)
                    || blocklisted_titles.contains(&cand.title.to_ascii_lowercase());
                let age_minutes = cand
                    .published_at
                    .map(|p| ((now - p).num_minutes().max(0)) as f64)
                    .unwrap_or(10_000.0);
                let flags = IndexerFlags::from_torznab_factors(
                    cand.is_freeleech,
                    cand.download_volume_factor,
                    cand.upload_volume_factor,
                    &cand.extra,
                );

                let mut decision = evaluate_download_decision(&DecisionEvaluationInput {
                    release_title: cand.title.clone(),
                    protocol: cand.protocol.clone(),
                    size_bytes: cand.size_bytes,
                    seeders: cand.seeders,
                    peers: cand.leechers.map(|l| l + cand.seeders.unwrap_or(0)),
                    min_seeders: 0,
                    age_minutes,
                    indexer_id: cand.indexer_id.clone(),
                    indexer_priority: 25,
                    indexer_flags: flags,
                    blocklisted: is_bl,
                    user_invoked_search,
                    proper_preference: ProperDownloadTypes::PreferAndUpgrade,
                    rules,
                    item_tags,
                    existing_disk,
                    existing_queue,
                    domain: DomainDecisionContext::Tv {
                        parsed: &parsed,
                        is_anime,
                        episode_runtimes_mins: runtimes,
                        episode_air_dates: air_dates,
                        allow_multi_season: true,
                        allow_split_episode,
                        season_pack_only: false,
                        original_language: meta.original_language,
                    },
                });
                if !scope_ok {
                    decision.approved = false;
                    decision
                        .rejections
                        .push(monarr_scoring::DownloadRejection::permanent(
                            monarr_scoring::DownloadRejectionReason::TitleMismatch,
                            "This release could not be matched to the selected episodes."
                                .to_owned(),
                        ));
                }
                if !title_matched {
                    decision.approved = false;
                    decision
                        .rejections
                        .push(monarr_scoring::DownloadRejection::permanent(
                            monarr_scoring::DownloadRejectionReason::TitleMismatch,
                            format!(
                                "Release title '{}' does not match series '{}'",
                                cand.title, item.title
                            ),
                        ));
                }

                SonarrCandidateDecision {
                    candidate: cand.clone(),
                    decision,
                    title_matched,
                    target_node_ids: target_ids,
                }
            })
            .collect();

        let now = Utc::now();
        evaluated.sort_by(|a, b| {
            let pa = parse_episode_title(&a.candidate.title);
            let pb = parse_episode_title(&b.candidate.title);
            let ca = ComparableDecision {
                decision: &a.decision,
                protocol: &a.candidate.protocol,
                is_full_season: pa.full_season && !pa.is_partial_season,
                episode_count: a.target_node_ids.len().max(1),
                first_episode_number: pa.episode_numbers.first().copied().unwrap_or(1),
                is_anime,
                indexer_priority: 25,
                seeders: a.candidate.seeders.unwrap_or(0),
                peers: a.candidate.leechers.unwrap_or(0) + a.candidate.seeders.unwrap_or(0),
                age_hours: a
                    .candidate
                    .published_at
                    .map(|p| (now - p).num_hours().max(0) as f64)
                    .unwrap_or(48.0),
                size_bytes: a.candidate.size_bytes,
                prefer_indexer_flags: true,
            };
            let cb = ComparableDecision {
                decision: &b.decision,
                protocol: &b.candidate.protocol,
                is_full_season: pb.full_season && !pb.is_partial_season,
                episode_count: b.target_node_ids.len().max(1),
                first_episode_number: pb.episode_numbers.first().copied().unwrap_or(1),
                is_anime,
                indexer_priority: 25,
                seeders: b.candidate.seeders.unwrap_or(0),
                peers: b.candidate.leechers.unwrap_or(0) + b.candidate.seeders.unwrap_or(0),
                age_hours: b
                    .candidate
                    .published_at
                    .map(|p| (now - p).num_hours().max(0) as f64)
                    .unwrap_or(48.0),
                size_bytes: b.candidate.size_bytes,
                prefer_indexer_flags: true,
            };
            compare_decisions_descending(
                &ca,
                &cb,
                profile,
                delay_profile,
                ProperDownloadTypes::PreferAndUpgrade,
                false,
            )
        });
        evaluated
    }

    pub fn plan_sonarr_import_path(
        item: &CatalogItem,
        target_episodes: &[CatalogNode],
        source_path: &Path,
        naming: &SonarrNamingConfig,
        release_title: &str,
        custom_formats: &[String],
    ) -> PathBuf {
        let meta = SonarrSeriesMeta::from_catalog_item(item);
        let parsed = parse_episode_title(release_title);
        let ext = source_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("mkv");
        let season_number = target_episodes
            .first()
            .and_then(|n| n.index_number)
            .or_else(|| parsed.season_numbers.first().copied())
            .unwrap_or(1);
        let episode_numbers = if target_episodes.is_empty() {
            if parsed.episode_numbers.is_empty() {
                vec![1]
            } else {
                parsed.episode_numbers.clone()
            }
        } else {
            target_episodes
                .iter()
                .filter_map(|n| n.secondary_index)
                .collect()
        };
        let episode_title = target_episodes
            .first()
            .map(|n| n.title.clone())
            .unwrap_or_else(|| {
                format!("Episode {}", episode_numbers.first().copied().unwrap_or(1))
            });
        let air_date = target_episodes
            .first()
            .and_then(Self::episode_air_date)
            .map(|date| date.to_string())
            .or(parsed.air_date.clone());

        let item_base_root = {
            let norm_title = normalize_search_title(&item.title);
            let tail_matches = item
                .root_path
                .file_name()
                .and_then(|f| f.to_str())
                .is_some_and(|f| {
                    !norm_title.is_empty() && normalize_search_title(f).starts_with(&norm_title)
                });
            if tail_matches {
                item.root_path
                    .parent()
                    .unwrap_or(&item.root_path)
                    .to_path_buf()
            } else {
                item.root_path.clone()
            }
        };
        let base_root = item
            .metadata_json
            .get("root_folder_path")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .filter(|cand| {
                cand.is_absolute() == item_base_root.is_absolute()
                    && !cand
                        .components()
                        .any(|c| matches!(c, std::path::Component::ParentDir))
                    && (cand == &item_base_root || cand.starts_with(&item_base_root))
            })
            .unwrap_or(item_base_root);
        build_sonarr_episode_path(
            &base_root,
            naming,
            &SonarrRenameContext {
                series_title: item.title.clone(),
                series_year: item.year,
                imdb_id: meta.imdb_id,
                tvdb_id: meta.tvdb_id,
                tmdb_id: meta.tmdb_id,
                season_number,
                episode_numbers,
                absolute_numbers: parsed.absolute_episode_numbers,
                episode_title,
                air_date,
                is_daily: meta.series_type == SeriesType::Daily,
                is_anime: meta.series_type == SeriesType::Anime,
                flatten_season_folder: !meta.season_folder,
                quality: parsed.quality,
                release_group: parsed.release_group,
                custom_formats: custom_formats.to_vec(),
                original_filename: source_path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .unwrap_or_default()
                    .to_string(),
            },
            ext,
        )
    }

    pub fn compute_series_stats(nodes: &[CatalogNode], files: &[MediaFileEntry]) -> SeriesStats {
        let mut by_season: BTreeMap<i32, Vec<&CatalogNode>> = BTreeMap::new();
        let mut node_to_season: HashMap<&str, i32> = HashMap::new();
        for n in nodes {
            if n.node_kind == CatalogNodeKind::Episode {
                let s_num = n.index_number.unwrap_or(0);
                node_to_season.insert(n.id.as_str(), s_num);
                by_season.entry(s_num).or_default().push(n);
            }
        }
        let mut size_by_season: HashMap<i32, u64> = HashMap::new();
        let total_size_bytes: u64 = files.iter().map(|f| f.size_bytes).sum();
        for f in files {
            let fname = f
                .path
                .file_name()
                .and_then(|s| s.to_str())
                .unwrap_or_default();
            let parsed = parse_episode_title(fname);
            let season_opt = parsed.season_numbers.first().copied().or_else(|| {
                Self::resolve_file_to_episodes(&parsed, nodes, &[], false)
                    .first()
                    .and_then(|nid| node_to_season.get(nid.as_str()).copied())
            });
            if let Some(s_num) = season_opt {
                *size_by_season.entry(s_num).or_default() += f.size_bytes;
            }
        }
        let mut seasons = Vec::new();
        let mut total_eps = 0usize;
        let mut total_avail = 0usize;
        let mut total_monitored = 0usize;
        for (s_num, eps) in by_season {
            let ep_c = eps.len();
            let avail_c = eps
                .iter()
                .filter(|e| e.status == NodeStatus::Available)
                .count();
            let mon_c = eps.iter().filter(|e| e.monitored).count();
            total_eps += ep_c;
            total_avail += avail_c;
            total_monitored += mon_c;
            let pct = if ep_c == 0 {
                0.0
            } else {
                (avail_c as f64 / ep_c as f64) * 100.0
            };
            seasons.push(SeasonStats {
                season_number: s_num,
                episode_count: ep_c,
                available_count: avail_c,
                monitored_count: mon_c,
                total_size_bytes: size_by_season.get(&s_num).copied().unwrap_or(0),
                percent_complete: pct,
            });
        }
        let percent_of_episodes = if total_eps == 0 {
            0.0
        } else {
            (total_avail as f64 / total_eps as f64) * 100.0
        };
        SeriesStats {
            season_count: seasons.iter().filter(|s| s.season_number > 0).count(),
            episode_count: total_eps,
            episode_file_count: files.len(),
            monitored_count: total_monitored,
            total_size_bytes,
            percent_of_episodes,
            seasons,
        }
    }

    /// Recompute TV series `catalog_items.status` from episode nodes so importing a single
    /// episode into a multi-episode series marks it `"partial"` rather than `"available"`.
    pub fn compute_tv_item_status(
        nodes: &[CatalogNode],
        series_monitored: bool,
        now: DateTime<Utc>,
    ) -> &'static str {
        let episodes: Vec<&CatalogNode> = nodes
            .iter()
            .filter(|n| n.node_kind == CatalogNodeKind::Episode)
            .collect();
        let any_available = episodes.iter().any(|e| e.status == NodeStatus::Available);
        let aired_monitored: Vec<&CatalogNode> = episodes
            .iter()
            .copied()
            .filter(|e| e.monitored && e.air_or_release_at.is_some_and(|dt| dt <= now))
            .collect();

        if !aired_monitored.is_empty()
            && aired_monitored
                .iter()
                .all(|e| e.status == NodeStatus::Available)
        {
            return "available";
        }
        if any_available {
            return "partial";
        }
        if series_monitored || episodes.iter().any(|e| e.monitored) {
            "wanted"
        } else {
            "unmonitored"
        }
    }

    /// Group missing aired monitored episodes into season-pack targets (>=3 missing episodes
    /// in a regular season) or individual episode targets.
    pub fn group_missing_episodes_for_hunt(
        nodes: &[CatalogNode],
        now: DateTime<Utc>,
    ) -> Vec<TvHuntTarget> {
        let mut by_season: BTreeMap<i32, Vec<&CatalogNode>> = BTreeMap::new();
        let mut season_node_ids: HashMap<i32, String> = HashMap::new();
        for n in nodes {
            if matches!(
                n.node_kind,
                CatalogNodeKind::Season | CatalogNodeKind::Special
            ) {
                if let Some(s) = n.index_number {
                    season_node_ids.insert(s, n.id.clone());
                }
            } else if n.node_kind == CatalogNodeKind::Episode
                && n.monitored
                && n.status != NodeStatus::Available
                && n.air_or_release_at.is_some_and(|dt| dt <= now)
            {
                by_season
                    .entry(n.index_number.unwrap_or(0))
                    .or_default()
                    .push(n);
            }
        }

        let mut targets = Vec::new();
        for (s_num, eps) in by_season {
            if s_num > 0 && eps.len() >= 3 {
                targets.push(TvHuntTarget::SeasonPack {
                    season_number: s_num,
                    season_node_id: season_node_ids.get(&s_num).cloned(),
                    episode_node_ids: eps.into_iter().map(|e| e.id.clone()).collect(),
                });
            } else {
                for ep in eps {
                    targets.push(TvHuntTarget::Episode {
                        node_id: ep.id.clone(),
                        season_number: s_num,
                        episode_number: ep.secondary_index.unwrap_or(0),
                    });
                }
            }
        }
        targets
    }
}

impl ArrCatalogDomain for SonarrDomain {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::MediaTv)
            .expect("sonarr metadata registered")
    }

    fn build_search_queries(
        &self,
        item: &CatalogItem,
        node: Option<&CatalogNode>,
        ids: &[ExternalIdRef],
    ) -> Vec<SearchQuery> {
        Self::build_sonarr_search_queries(item, node, ids, &[])
    }

    fn evaluate_candidate(
        &self,
        release_title: &str,
        profile: &str,
        _item: &CatalogItem,
    ) -> DomainScoreResult {
        let eval = evaluate_release(release_title, &QualityProfile::preset(profile));
        let mut reasons = eval.reject_reasons;
        for hit in eval.hits {
            reasons.push(format!("{}: {:+}", hit.name, hit.score));
        }
        DomainScoreResult {
            accepted: eval.accepted,
            total_score: eval.total_score,
            cutoff_met: eval.meets_cutoff,
            quality_label: eval.parsed.quality_label,
            reasons,
        }
    }

    fn plan_import_path(
        &self,
        item: &CatalogItem,
        node: Option<&CatalogNode>,
        source_path: &Path,
        quality_label: &str,
    ) -> PathBuf {
        let safe_title = sanitize_path_segment(&item.title);
        let safe_quality = sanitize_path_segment(quality_label);
        let ext_raw = source_path
            .extension()
            .and_then(|e| e.to_str())
            .unwrap_or("mkv");
        let ext: String = ext_raw
            .chars()
            .filter(|c| c.is_ascii_alphanumeric())
            .collect();
        let safe_ext = if ext.is_empty() { "mkv" } else { ext.as_str() };
        let season = node.and_then(|n| n.index_number).unwrap_or(1).max(0);
        let episode = node.and_then(|n| n.secondary_index).unwrap_or(1).max(0);
        let norm_title = normalize_search_title(&item.title);
        let series_dir = if item
            .root_path
            .file_name()
            .and_then(|f| f.to_str())
            .is_some_and(|f| {
                f == safe_title
                    || (!norm_title.is_empty()
                        && normalize_search_title(f).starts_with(&norm_title))
            }) {
            item.root_path.clone()
        } else {
            item.root_path.join(&safe_title)
        };
        let leaf = format!("{safe_title} - S{season:02}E{episode:02} [{safe_quality}].{safe_ext}");
        let candidate = series_dir.join(format!("Season {season:02}")).join(&leaf);
        if !candidate
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir))
            && candidate.starts_with(&item.root_path)
        {
            candidate
        } else {
            item.root_path.join(leaf)
        }
    }

    fn release_gate(&self, _item: &CatalogItem, node: Option<&CatalogNode>) -> ReleaseGateStatus {
        if let Some(air) = node.and_then(|n| n.air_or_release_at) {
            if air > Utc::now() {
                return ReleaseGateStatus::Unreleased {
                    release_date: Some(air),
                    reason: format!("episode airs on {}", air.format("%Y-%m-%d")),
                };
            }
        }
        ReleaseGateStatus::Available
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn episode_monitored_service_pilot_and_recent_behave_like_sonarr() {
        let now = Utc::now();
        let mut nodes = SonarrDomain::build_season_nodes(
            "sev",
            1,
            &[
                (1, "Pilot".into(), Some(now - Duration::days(300))),
                (2, "Second".into(), Some(now - Duration::days(20))),
            ],
            true,
        );
        nodes.extend(SonarrDomain::build_season_nodes(
            "sev",
            2,
            &[(1, "Upcoming".into(), Some(now + Duration::days(10)))],
            true,
        ));

        SonarrDomain::apply_monitor_type(
            &mut nodes,
            MonitorType::Pilot,
            SeriesStatus::Continuing,
            now,
        );
        let s1 = nodes.iter().find(|n| n.id == "sev:s01").unwrap();
        let s1e1 = nodes.iter().find(|n| n.id == "sev:s01e01").unwrap();
        let s1e2 = nodes.iter().find(|n| n.id == "sev:s01e02").unwrap();
        assert!(!s1.monitored);
        assert!(s1e1.monitored);
        assert!(!s1e2.monitored);

        SonarrDomain::apply_monitor_type(
            &mut nodes,
            MonitorType::Recent,
            SeriesStatus::Continuing,
            now,
        );
        assert!(
            !nodes
                .iter()
                .find(|n| n.id == "sev:s01e01")
                .unwrap()
                .monitored
        );
        assert!(
            nodes
                .iter()
                .find(|n| n.id == "sev:s01e02")
                .unwrap()
                .monitored
        );
        assert!(
            nodes
                .iter()
                .find(|n| n.id == "sev:s02e01")
                .unwrap()
                .monitored
        );
    }

    #[test]
    fn season_pack_with_episodes_four_and_nine_present_searches_for_eight_and_maps_all_ten() {
        let now = Utc::now();
        let episodes: Vec<_> = (1..=10)
            .map(|e| (e, format!("Episode {e}"), Some(now - Duration::days(30))))
            .collect();
        let mut nodes = SonarrDomain::build_season_nodes("survey", 1, &episodes, true);
        for node in &mut nodes {
            if matches!(node.id.as_str(), "survey:s01e04" | "survey:s01e09") {
                node.status = NodeStatus::Available;
            }
        }
        let episode_id = |n| format!("survey:s01e{n:02}");
        assert_eq!(
            SonarrDomain::group_missing_episodes_for_hunt(&nodes, now),
            vec![TvHuntTarget::SeasonPack {
                season_number: 1,
                season_node_id: Some("survey:s01".into()),
                episode_node_ids: [1, 2, 3, 5, 6, 7, 8, 10].map(episode_id).to_vec(),
            }]
        );

        // Search gaps must never turn into a partial file selection. The
        // storage and torrent checks still decide which bytes can be reused.
        let pack = parse_episode_title("Winter.Survey.S01.1080p.WEB-DL-GRP");
        assert_eq!(
            SonarrDomain::resolve_file_to_episodes(&pack, &nodes, &[], false),
            (1..=10).map(episode_id).collect::<Vec<_>>()
        );
    }

    #[test]
    fn season_pack_resolution_maps_multiple_episodes() {
        let now = Utc::now();
        let nodes = SonarrDomain::build_season_nodes(
            "sev",
            1,
            &[
                (1, "Ep1".into(), Some(now)),
                (2, "Ep2".into(), Some(now)),
                (3, "Ep3".into(), Some(now)),
            ],
            true,
        );
        let multi = parse_episode_title("Severance.S01E01-E02.1080p.WEB-DL-NTb");
        let ids = SonarrDomain::resolve_file_to_episodes(&multi, &nodes, &[], false);
        assert_eq!(ids, vec!["sev:s01e01", "sev:s01e02"]);

        let mut all_nodes = SonarrDomain::build_season_nodes(
            "sev",
            0,
            &[(1, "Unaired Special".into(), None)],
            true,
        );
        all_nodes.extend(SonarrDomain::build_season_nodes(
            "sev",
            1,
            &[(1, "Ep1".into(), Some(now + Duration::days(3)))],
            true,
        ));
        SonarrDomain::apply_monitor_type(
            &mut all_nodes,
            MonitorType::Future,
            SeriesStatus::Continuing,
            now,
        );
        assert!(
            !all_nodes
                .iter()
                .find(|n| n.id == "sev:s00e01")
                .unwrap()
                .monitored
        );
        assert!(
            all_nodes
                .iter()
                .find(|n| n.id == "sev:s01e01")
                .unwrap()
                .monitored
        );
    }

    #[test]
    fn explicit_pairs_do_not_expand_each_number_as_a_separate_scene_bundle() {
        let mut nodes = SonarrDomain::build_season_nodes(
            "series",
            5,
            &[
                (1, "Lights, Sirens, Action!".into(), None),
                (2, "Symbie's Slimy Scheme".into(), None),
                (3, "One Fantastic Surprise Party".into(), None),
                (4, "Kitty Cat Chaos".into(), None),
                (5, "Remote-Controlled Zola".into(), None),
                (6, "Super Cat".into(), None),
                (7, "Another Story".into(), None),
                (8, "The End".into(), None),
            ],
            true,
        );
        for node in &mut nodes {
            if let Some(e) = node.secondary_index {
                node.domain_meta = serde_json::json!({
                    "scene_season_number": 5,
                    "scene_episode_number": (e + 1) / 2,
                });
            }
        }
        let resolve = |name| {
            SonarrDomain::resolve_file_to_episodes(&parse_episode_title(name), &nodes, &[], true)
        };
        let first = "Series.S05E01E02.Lights.Sirens.Action.-.Symbies.Slimy.Scheme.DSNP.WEB-DL.mkv";
        let second = "Series.S05E03E04.One.Fantastic.Surprise.Party.-.Kitty.Cat.Chaos.720p.mkv";
        for (name, expected) in [
            (first, ["series:s05e01", "series:s05e02"]),
            (second, ["series:s05e03", "series:s05e04"]),
        ] {
            assert_eq!(resolve(name), expected);
            assert_eq!(
                SonarrDomain::explicit_episode_ids_with_titles(&parse_episode_title(name), &nodes)
                    .unwrap(),
                expected
            );
        }
        // Raw release names can omit story titles. Historical repairs still require both.
        let untitled = "Series.S05E03E04.720p.DSNP.WEB-DL";
        assert_eq!(resolve(untitled), ["series:s05e03", "series:s05e04"]);
        for name in [
            untitled,
            "Series.S05E03E04.Kitty.Cat.Chaos.720p",
            "Series.S05E03E04.Kitty.Cat.Chaos.One.Fantastic.Surprise.Party",
            "Series.S05E03E04.One.Fantastic.Surprise.Party.Kitty.Cat.Chaotic",
        ] {
            assert!(SonarrDomain::explicit_episode_ids_with_titles(
                &parse_episode_title(name),
                &nodes
            )
            .is_none());
        }
        assert_eq!(
            resolve("Series.S05E02.720p"),
            ["series:s05e03", "series:s05e04"]
        );
        let all_four = "Series.S05E01E02.Lights.Sirens.Action.-.Symbies.Slimy.Scheme.-.One.Fantastic.Surprise.Party.-.Kitty.Cat.Chaos.720p";
        assert_eq!(
            resolve(all_four),
            [
                "series:s05e01",
                "series:s05e02",
                "series:s05e03",
                "series:s05e04"
            ]
        );
        assert!(SonarrDomain::explicit_episode_ids_with_titles(
            &parse_episode_title(all_four),
            &nodes
        )
        .is_none());
        assert!(resolve("Series.S05E08E09.720p").is_empty());
    }

    fn btn_candidate(title: &str, tvdb: u64) -> ReleaseCandidate {
        ReleaseCandidate {
            id: title.into(),
            indexer_id: "btn".into(),
            indexer_name: "BTN".into(),
            title: title.into(),
            download_url: String::new(),
            info_hash: None,
            size_bytes: 600_000_000,
            seeders: Some(10),
            leechers: Some(0),
            is_freeleech: true,
            download_volume_factor: 0.0,
            upload_volume_factor: 1.0,
            published_at: Some(Utc::now()),
            categories: vec![5000],
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: Some(tvdb),
            protocol: "torrent".into(),
            extra: BTreeMap::new(),
        }
    }

    #[test]
    fn scoped_btn_pair_requires_a_matching_series_and_both_numbered_stories() {
        let now = Utc::now();
        let item = CatalogItem {
            id: "series".into(),
            kind: MediaKind::Tv,
            title: "Spidey and His Amazing Friends".into(),
            year: Some(2021),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from("/tv"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({
                "tvdb_id": 404491, "runtime": 12, "use_scene_numbering": true,
            }),
            created_at: now,
            updated_at: now,
        };
        let aired = Some(now - Duration::days(4));
        let nodes = SonarrDomain::build_season_nodes(
            &item.id,
            5,
            &[(21, "First".into(), aired), (22, "Second".into(), aired)],
            true,
        );
        let title =
            "Marvels.Spidey.and.His.Amazing.Friends.S05E21E22.720p.DSNP.WEB-DL.DDP5.1.H.264-LAZY";
        let mut pair = btn_candidate(title, 404491);
        pair.extra.insert(
            "btn_series".into(),
            "Marvel's Spidey and His Amazing Friends".into(),
        );
        pair.extra
            .insert("btn_series_fallback".into(), "true".into());
        let mut inferred = pair.clone();
        inferred
            .extra
            .insert("btn_inferred_tvdb".into(), "true".into());
        let mut related = pair.clone();
        related.title = title.replace("Marvels.", "Meet.");
        related.extra.insert(
            "btn_series".into(),
            "Meet Spidey and His Amazing Friends".into(),
        );
        let mut wrong_id = pair.clone();
        wrong_id.tvdb_id = Some(1);
        let rows = SonarrDomain::evaluate_sonarr_candidates(
            &item,
            &nodes,
            nodes.last(),
            &[pair, inferred, related, wrong_id],
            &ArrQualityProfile::preset(&item.quality_profile, item.kind),
            &[],
            &DelayProfile::default(),
            &[],
            &[],
            &[],
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            true,
        );
        assert_eq!(rows.len(), 4);
        for row in rows {
            let expected = row.candidate.title == title && row.candidate.tvdb_id == Some(404491);
            assert_eq!(row.title_matched, expected);
            assert_eq!(
                row.decision.approved, expected,
                "{:?}",
                row.decision.rejections
            );
            assert_eq!(row.target_node_ids, ["series:s05e21", "series:s05e22"]);
        }
    }

    #[test]
    fn part_release_needs_the_same_part_as_the_catalog_title() {
        let now = Utc::now();
        let item = CatalogItem {
            id: "series".into(),
            kind: MediaKind::Tv,
            title: "Series".into(),
            year: Some(2021),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from("/tv/Series"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({"tvdb_id": 1, "runtime": 45}),
            created_at: now,
            updated_at: now,
        };
        let aired = Some(now - Duration::days(4));
        let nodes = SonarrDomain::build_season_nodes(
            &item.id,
            1,
            &[
                (1, "Part One".into(), aired),
                (2, "The Heist".into(), aired),
                (3, "Part III".into(), aired),
            ],
            true,
        );
        let cases = [
            ("Series.S01E01.Part.1.720p.WEB-DL-GRP", true),
            ("Series.S01E01.Part.2.720p.WEB-DL-GRP", false),
            ("Series.S01E01a.720p.WEB-DL-GRP", false),
            ("Series.S01E02.Part.1.720p.WEB-DL-GRP", false),
            ("Series.S01E03.Part.3.720p.WEB-DL-GRP", true),
        ];
        let rows = SonarrDomain::evaluate_sonarr_candidates(
            &item,
            &nodes,
            None,
            &cases.map(|(title, _)| btn_candidate(title, 1)),
            &ArrQualityProfile::preset(&item.quality_profile, item.kind),
            &[],
            &DelayProfile::default(),
            &[],
            &[],
            &[],
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            true,
        );
        for (title, approved) in cases {
            let row = rows.iter().find(|r| r.candidate.title == title).unwrap();
            assert_eq!(
                row.decision.approved, approved,
                "{title}: {:?}",
                row.decision.rejections
            );
        }
    }

    #[test]
    fn daily_episodes_use_the_local_air_date() {
        let now = Utc::now();
        // 23:00 on 13 March in New York is already 14 March in UTC.
        let utc = "2025-03-14T03:00:00Z".parse::<DateTime<Utc>>().unwrap();
        let item = CatalogItem {
            id: "daily".into(),
            kind: MediaKind::Tv,
            title: "The Daily Show".into(),
            year: Some(1996),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from("/tv/The Daily Show"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({ "series_type": "daily" }),
            created_at: now,
            updated_at: now,
        };
        let mut nodes = SonarrDomain::build_season_nodes(
            &item.id,
            30,
            &[
                (31, "First".into(), Some(utc)),
                (32, "Second".into(), Some(utc + Duration::days(1))),
            ],
            true,
        );
        nodes.retain(|n| n.node_kind == CatalogNodeKind::Episode);
        nodes[0].domain_meta["air_date"] = serde_json::json!("2025-03-13");
        nodes[1].domain_meta["air_date"] = serde_json::json!("2025-03-14");

        let local = NaiveDate::from_ymd_opt(2025, 3, 13).unwrap();
        let queries = SonarrDomain::build_sonarr_search_queries(&item, nodes.first(), &[], &[]);
        assert_eq!(queries[0].air_date, Some(local));
        assert_eq!(
            queries[0].text.as_deref(),
            Some("The Daily Show 2025-03-13")
        );

        let title = "The.Daily.Show.2025.03.14.Guest.1080p.WEB.h264-GRP";
        let parsed = parse_episode_title(title);
        assert_eq!(
            SonarrDomain::resolve_file_to_episodes(&parsed, &nodes, &[], false),
            [nodes[1].id.clone()]
        );
        let path = SonarrDomain::plan_sonarr_import_path(
            &item,
            &nodes[..1],
            Path::new("/downloads/file.mkv"),
            &SonarrNamingConfig::default(),
            title,
            &[],
        );
        assert!(path.to_string_lossy().contains("2025-03-13"), "{path:?}");

        // A row from before the date was stored still uses its UTC date.
        nodes[0].domain_meta = serde_json::json!({});
        assert_eq!(
            SonarrDomain::episode_air_date(&nodes[0]),
            Some(utc.date_naive())
        );
    }

    #[test]
    fn episode_search_accepts_matching_btn_season_pack_with_all_episode_targets() {
        let now = Utc::now();
        let item = CatalogItem {
            id: "diplomat".into(),
            kind: MediaKind::Tv,
            title: "The Diplomat".into(),
            year: Some(2023),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from("/tv/The Diplomat"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({"tvdb_id": 415239, "runtime": 50}),
            created_at: now,
            updated_at: now,
        };
        let episodes: Vec<_> = (1..=8)
            .map(|e| (e, format!("Episode {e}"), Some(now - Duration::days(7))))
            .collect();
        let mut nodes = SonarrDomain::build_season_nodes(&item.id, 3, &episodes, true);
        nodes.extend(SonarrDomain::build_season_nodes(
            &item.id, 4, &episodes, true,
        ));
        let selected = nodes.iter().find(|n| n.id == "diplomat:s04e05").unwrap();
        let [wrong_season, full_season] = [3, 4].map(|season| ReleaseCandidate {
            id: format!("pack-{season}"),
            size_bytes: 16_000_000_000,
            ..btn_candidate(
                &format!("The.Diplomat.US.S{season:02}.1080p.NF.WEB-DL.DDP5.1.H.264-NTb"),
                415239,
            )
        });
        // A much more heavily seeded single ranks behind an equally
        // approved full season with the same quality, formats and protocol.
        let single = ReleaseCandidate {
            id: "single".into(),
            size_bytes: 2_000_000_000,
            seeders: Some(1000),
            ..btn_candidate(
                "The.Diplomat.US.S04E05.1080p.NF.WEB-DL.DDP5.1.H.264-NTb",
                415239,
            )
        };
        let rows = SonarrDomain::evaluate_sonarr_candidates(
            &item,
            &nodes,
            Some(selected),
            &[single, wrong_season, full_season],
            &ArrQualityProfile::preset(&item.quality_profile, item.kind),
            &[],
            &DelayProfile::default(),
            &[],
            &[],
            &[],
            &HashSet::new(),
            &HashSet::new(),
            &HashMap::new(),
            &HashMap::new(),
            true,
        );
        let single = rows.iter().find(|r| r.candidate.id == "single").unwrap();
        assert!(single.decision.approved, "{:?}", single.decision.rejections);
        assert_eq!(single.target_node_ids, std::slice::from_ref(&selected.id));
        assert_eq!(rows[0].candidate.id, "pack-4");
        let matching = rows.iter().find(|r| r.candidate.id == "pack-4").unwrap();
        assert!(matching.title_matched);
        assert!(
            matching.decision.approved,
            "{:?}",
            matching.decision.rejections
        );
        assert_eq!(
            matching.target_node_ids,
            (1..=8)
                .map(|e| format!("diplomat:s04e{e:02}"))
                .collect::<Vec<_>>()
        );
        let wrong = rows.iter().find(|r| r.candidate.id == "pack-3").unwrap();
        assert!(wrong.title_matched);
        assert!(!wrong.decision.approved);
        assert!(wrong
            .decision
            .rejections
            .iter()
            .any(|r| r.reason == monarr_scoring::DownloadRejectionReason::TitleMismatch));
    }

    #[test]
    fn daily_anime_and_status_and_hunt_grouping_parity() {
        let now = Utc::now();
        let aired = now - Duration::days(2);
        let mut nodes = SonarrDomain::build_season_nodes(
            "show",
            1,
            &[
                (1, "Ep1".into(), Some(aired)),
                (2, "Ep2".into(), Some(aired)),
                (3, "Ep3".into(), Some(aired)),
            ],
            true,
        );
        // 0 available -> wanted
        assert_eq!(
            SonarrDomain::compute_tv_item_status(&nodes, true, now),
            "wanted"
        );

        // Group >=3 missing episodes in a season as a single SeasonPack hunt target
        let targets = SonarrDomain::group_missing_episodes_for_hunt(&nodes, now);
        assert_eq!(
            targets,
            vec![TvHuntTarget::SeasonPack {
                season_number: 1,
                season_node_id: Some("show:s01".into()),
                episode_node_ids: vec![
                    "show:s01e01".into(),
                    "show:s01e02".into(),
                    "show:s01e03".into()
                ],
            }]
        );

        // Single episode available -> partial (NOT available!)
        nodes[1].status = NodeStatus::Available;
        assert_eq!(
            SonarrDomain::compute_tv_item_status(&nodes, true, now),
            "partial"
        );
        let targets_after = SonarrDomain::group_missing_episodes_for_hunt(&nodes, now);
        assert_eq!(targets_after.len(), 2);

        // All monitored aired available -> available
        nodes[2].status = NodeStatus::Available;
        nodes[3].status = NodeStatus::Available;
        assert_eq!(
            SonarrDomain::compute_tv_item_status(&nodes, true, now),
            "available"
        );

        // Daily air_date query & resolution
        let daily_item = CatalogItem {
            id: "daily1".into(),
            kind: MediaKind::Tv,
            title: "The Daily Show".into(),
            year: Some(1996),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from("/tv/The Daily Show"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({ "series_type": "daily" }),
            created_at: now,
            updated_at: now,
        };
        let daily_ep = CatalogNode {
            id: "daily1:s01e01".into(),
            catalog_item_id: "daily1".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Guest".into(),
            monitored: true,
            air_or_release_at: Some(aired),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        let dq = SonarrDomain::build_sonarr_search_queries(&daily_item, Some(&daily_ep), &[], &[]);
        assert_eq!(dq[0].air_date, Some(aired.date_naive()));

        // Anime absolute_episode query & resolution
        let anime_item = CatalogItem {
            id: "ani1".into(),
            kind: MediaKind::Tv,
            title: "Frieren".into(),
            year: Some(2023),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from("/tv/Frieren"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({ "series_type": "anime", "tvdb_id": 424536 }),
            created_at: now,
            updated_at: now,
        };
        let anime_ep = CatalogNode {
            id: "ani1:s01e28".into(),
            catalog_item_id: "ani1".into(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(28),
            title: "Finale".into(),
            monitored: true,
            air_or_release_at: Some(aired),
            status: NodeStatus::Wanted,
            cutoff_met: false,
            domain_meta: serde_json::json!({ "absolute_episode_number": 28 }),
            created_at: now,
            updated_at: now,
        };
        let aq = SonarrDomain::build_sonarr_search_queries(&anime_item, Some(&anime_ep), &[], &[]);
        assert_eq!(aq[0].absolute_episode, Some(28));
        let parsed_ani = parse_episode_title("[SubsPlease] Frieren - 28 (1080p)");
        let ani_ids = SonarrDomain::resolve_file_to_episodes(&parsed_ani, &[anime_ep], &[], false);
        assert_eq!(ani_ids, vec!["ani1:s01e28"]);
    }

    #[test]
    fn as05_sonarr_ignores_out_of_root_metadata_and_sanitizes_quality_label() {
        let now = Utc::now();
        let item = CatalogItem {
            id: "tv-sec".into(),
            kind: MediaKind::Tv,
            title: "Safe Show".into(),
            year: Some(2024),
            external_id: None,
            monitored: true,
            quality_profile: "HD-1080p".into(),
            root_path: PathBuf::from("/tv/Safe Show"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({ "root_folder_path": "/etc" }),
            created_at: now,
            updated_at: now,
        };
        let planned = SonarrDomain::plan_sonarr_import_path(
            &item,
            &[],
            Path::new("/downloads/Safe.Show.S01E01.1080p.mkv"),
            &SonarrNamingConfig::default(),
            "Safe.Show.S01E01.1080p",
            &[],
        );
        assert!(planned.starts_with(Path::new("/tv")), "got {planned:?}");
        assert!(!planned.starts_with(Path::new("/etc")));

        let domain = SonarrDomain;
        let legacy = domain.plan_import_path(
            &item,
            None,
            Path::new("/downloads/Safe.Show.S01E01.mkv"),
            "../../evil",
        );
        assert!(legacy.starts_with(&item.root_path), "got {legacy:?}");
        assert!(!legacy
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir)));
        assert!(!legacy.to_string_lossy().contains("Safe Show/Safe Show"));
    }

    #[test]
    fn as40_as41_scene_mapping_daily_ids_and_season_stats_work() {
        let now = Utc::now();
        let item = CatalogItem {
            id: "tv-daily".into(),
            kind: MediaKind::Tv,
            title: "Daily Show".into(),
            year: Some(2024),
            external_id: Some("tvdb:123".into()),
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/tv"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({ "tvdbId": 123, "seriesType": "daily", "useSceneNumbering": false }),
            created_at: now,
            updated_at: now,
        };
        let queries = SonarrDomain::build_sonarr_search_queries(&item, None, &[], &[]);
        assert!(queries.iter().any(|q| q.tvdb_id == Some(123)));

        let s1e1 = CatalogNode {
            id: "s01e01".into(),
            catalog_item_id: item.id.clone(),
            parent_node_id: None,
            node_kind: CatalogNodeKind::Episode,
            index_number: Some(1),
            secondary_index: Some(1),
            title: "Ep 1".into(),
            monitored: true,
            air_or_release_at: None,
            status: NodeStatus::Available,
            cutoff_met: true,
            domain_meta: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        let s2e1 = CatalogNode {
            id: "s02e01".into(),
            index_number: Some(2),
            ..s1e1.clone()
        };
        let sm = SceneMappingRow {
            id: "sm-other".into(),
            tvdb_id: 999,
            title: "Other".into(),
            parse_term: "Other".into(),
            search_term: "Other".into(),
            season_number: Some(1),
            scene_season_number: Some(2),
            scene_origin: None,
            updated_at: now,
        };
        let parsed = parse_episode_title("Show.S02E01.1080p.WEB-DL");
        let resolved = SonarrDomain::resolve_file_to_episodes(
            &parsed,
            &[s1e1.clone(), s2e1.clone()],
            &[sm],
            false,
        );
        assert_eq!(resolved, vec!["s02e01".to_string()]);

        let files = vec![
            MediaFileEntry {
                id: "f1".into(),
                catalog_item_id: item.id.clone(),
                path: PathBuf::from("/tv/Show.S01E01.1080p.mkv"),
                size_bytes: 1_073_741_824,
                dev: 1,
                ino: 1,
                quality_label: "WEBDL-1080p".into(),
                score: 100,
                source_info_hash: None,
                imported_at: now,
            },
            MediaFileEntry {
                id: "f2".into(),
                catalog_item_id: item.id.clone(),
                path: PathBuf::from("/tv/Show.S02E01.1080p.mkv"),
                size_bytes: 2 * 1_073_741_824,
                dev: 1,
                ino: 2,
                quality_label: "WEBDL-1080p".into(),
                score: 100,
                source_info_hash: None,
                imported_at: now,
            },
        ];
        let stats = SonarrDomain::compute_series_stats(&[s1e1, s2e1], &files);
        assert_eq!(stats.seasons[0].total_size_bytes, 1_073_741_824);
        assert_eq!(stats.seasons[1].total_size_bytes, 2 * 1_073_741_824);
    }
}
