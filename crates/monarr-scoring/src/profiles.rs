use crate::custom_formats::CustomFormat;
use crate::quality::{ArrQuality, Language, QualityDefinition, Revision};
use monarr_core::MediaKind;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::cmp::Ordering;
use std::collections::{BTreeMap, HashMap};

/// Ranked index in an `ArrQualityProfile` mirroring `NzbDrone.Core.Profiles.Qualities.QualityIndex`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct QualityIndex {
    pub index: i32,
    pub group_index: usize,
}

impl Ord for QualityIndex {
    fn cmp(&self, other: &Self) -> Ordering {
        self.index
            .cmp(&other.index)
            .then_with(|| self.group_index.cmp(&other.group_index))
    }
}

impl PartialOrd for QualityIndex {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Quality entry or grouped qualities inside an `ArrQualityProfile`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QualityProfileItem {
    pub id: u32,
    pub name: Option<String>,
    pub quality: Option<ArrQuality>,
    #[serde(default)]
    pub items: Vec<ArrQuality>,
    pub allowed: bool,
    #[serde(default)]
    pub min_size: Option<f64>,
    #[serde(default)]
    pub max_size: Option<f64>,
    #[serde(default)]
    pub preferred_size: Option<f64>,
}

/// Complete Sonarr v4 / Radarr v5 `QualityProfile` with ordered qualities/groups and CF scores.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ArrQualityProfile {
    pub id: String,
    pub name: String,
    pub kind: MediaKind,
    pub upgrade_allowed: bool,
    pub cutoff_id: u32,
    pub items: Vec<QualityProfileItem>,
    pub min_format_score: i32,
    pub cutoff_format_score: i32,
    pub min_upgrade_format_score: i32,
    #[serde(default)]
    pub format_scores: BTreeMap<String, i32>,
    #[serde(default)]
    pub language: Option<Language>,
    #[serde(default)]
    pub source_app: Option<String>,
    #[serde(default)]
    pub quality_definitions: Vec<QualityDefinition>,
}

impl ArrQualityProfile {
    fn lookup_id(&self, q: ArrQuality) -> u32 {
        match self.kind {
            MediaKind::Movie => q.radarr_id(),
            _ => q.sonarr_id(),
        }
    }

    pub fn first_allowed_quality(&self) -> ArrQuality {
        for item in &self.items {
            if !item.allowed {
                continue;
            }
            if let Some(q) = item.quality {
                return q;
            }
            if let Some(q) = item.items.first() {
                return *q;
            }
        }
        ArrQuality::Unknown
    }

    pub fn last_allowed_quality(&self) -> ArrQuality {
        for item in self.items.iter().rev() {
            if !item.allowed {
                continue;
            }
            if let Some(q) = item.quality {
                return q;
            }
            if let Some(q) = item.items.last() {
                return *q;
            }
        }
        ArrQuality::Unknown
    }

    /// Mirrors `QualityProfile.GetIndex(int id, bool respectGroupOrder)`.
    pub fn get_index(&self, quality: ArrQuality, respect_group_order: bool) -> QualityIndex {
        let qid = self.lookup_id(quality);
        for (i, item) in self.items.iter().enumerate() {
            if item
                .quality
                .is_some_and(|q| q == quality || self.lookup_id(q) == qid)
            {
                return QualityIndex {
                    index: i as i32,
                    group_index: 0,
                };
            }
            if item.id > 0 && item.id == qid {
                return QualityIndex {
                    index: i as i32,
                    group_index: 0,
                };
            }
            for (g, gq) in item.items.iter().enumerate() {
                if *gq == quality || self.lookup_id(*gq) == qid {
                    return QualityIndex {
                        index: i as i32,
                        group_index: if respect_group_order { g } else { 0 },
                    };
                }
            }
        }
        QualityIndex {
            index: -1,
            group_index: 0,
        }
    }

    pub fn get_cutoff_index(&self) -> QualityIndex {
        for (i, item) in self.items.iter().enumerate() {
            if item.id == self.cutoff_id {
                return QualityIndex {
                    index: i as i32,
                    group_index: 0,
                };
            }
            if item
                .quality
                .is_some_and(|q| self.lookup_id(q) == self.cutoff_id)
            {
                return QualityIndex {
                    index: i as i32,
                    group_index: 0,
                };
            }
            if item
                .items
                .iter()
                .any(|q| self.lookup_id(*q) == self.cutoff_id)
            {
                return QualityIndex {
                    index: i as i32,
                    group_index: 0,
                };
            }
        }
        QualityIndex {
            index: -1,
            group_index: 0,
        }
    }

    pub fn is_quality_allowed(&self, quality: ArrQuality) -> bool {
        let idx = self.get_index(quality, false);
        if idx.index < 0 {
            return false;
        }
        self.items
            .get(idx.index as usize)
            .is_some_and(|item| item.allowed)
    }

    /// Mirrors `QualityModelComparer.Compare(Quality, Quality)`.
    pub fn compare_quality(&self, left: ArrQuality, right: ArrQuality) -> Ordering {
        self.get_index(left, false)
            .cmp(&self.get_index(right, false))
    }

    /// Mirrors `QualityProfile.CalculateCustomFormatScore`.
    pub fn calculate_custom_format_score(&self, matched: &[&CustomFormat]) -> i32 {
        matched
            .iter()
            .map(|cf| {
                self.format_scores
                    .get(&cf.id)
                    .or_else(|| self.format_scores.get(&cf.name))
                    .copied()
                    .or(cf.default_score)
                    .unwrap_or(0)
            })
            .sum()
    }

    pub fn apply_quality_definitions(&mut self, defs: &[QualityDefinition]) {
        let defaults = match self.kind {
            MediaKind::Movie => QualityDefinition::default_radarr_definitions(),
            _ => QualityDefinition::default_sonarr_definitions(),
        };
        let merged = QualityDefinition::merge_overrides(defaults, defs);
        self.quality_definitions = merged.clone();
        for item in &mut self.items {
            if let Some(q) = item.quality {
                if let Some(d) = merged.iter().find(|d| d.quality == q) {
                    item.min_size = d.min_size;
                    item.max_size = d.max_size;
                    item.preferred_size = d.preferred_size;
                }
            }
        }
    }

    /// Look up per-quality size bounds from explicit definitions, profile item, or Sonarr/Radarr defaults.
    pub fn size_bounds_for(&self, quality: ArrQuality) -> (Option<f64>, Option<f64>, Option<f64>) {
        if let Some(d) = self
            .quality_definitions
            .iter()
            .find(|d| d.quality == quality)
        {
            return (d.min_size, d.max_size, d.preferred_size);
        }
        let qi = self.get_index(quality, true);
        if qi.index >= 0 {
            if let Some(item) = self.items.get(qi.index as usize) {
                if item.min_size.is_some() || item.max_size.is_some() {
                    return (item.min_size, item.max_size, item.preferred_size);
                }
            }
        }
        let defs = match self.kind {
            MediaKind::Movie => QualityDefinition::default_radarr_definitions(),
            _ => QualityDefinition::default_sonarr_definitions(),
        };
        if let Some(d) = defs.into_iter().find(|d| d.quality == quality) {
            return (d.min_size, d.max_size, d.preferred_size);
        }
        (None, None, None)
    }

    /// Parse live Sonarr v3/v4 or Radarr v3/v5 `/api/v3/qualityprofile` object into executable `ArrQualityProfile`.
    pub fn from_arr_v3_json(
        val: &Value,
        kind: MediaKind,
        cf_names_by_id: &HashMap<u64, String>,
        source_app: &str,
    ) -> Option<Self> {
        let obj = val.as_object()?;
        let name = obj.get("name").and_then(Value::as_str)?.trim().to_string();
        if name.is_empty() {
            return None;
        }
        let arr_id = obj.get("id").and_then(Value::as_u64).unwrap_or(0);
        let id = format!("{source_app}:{arr_id}");
        let is_movie = kind == MediaKind::Movie;
        let map_q = |qid: u32| -> ArrQuality {
            if is_movie {
                ArrQuality::from_radarr_id(qid)
            } else {
                ArrQuality::from_sonarr_id(qid)
            }
        };

        let mut items = Vec::new();
        if let Some(raw_items) = obj.get("items").and_then(Value::as_array) {
            for ri in raw_items {
                let allowed = ri.get("allowed").and_then(Value::as_bool).unwrap_or(false);
                let item_id = ri.get("id").and_then(Value::as_u64).unwrap_or(0) as u32;
                let item_name = ri
                    .get("name")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned);
                let single_q = ri
                    .pointer("/quality/id")
                    .and_then(Value::as_u64)
                    .map(|q| map_q(q as u32))
                    .filter(|q| {
                        *q != ArrQuality::Unknown
                            || ri.pointer("/quality/id").and_then(Value::as_u64) == Some(0)
                    });
                let mut group_qs = Vec::new();
                if let Some(sub) = ri.get("items").and_then(Value::as_array) {
                    for si in sub {
                        if let Some(sq) = si.pointer("/quality/id").and_then(Value::as_u64) {
                            group_qs.push(map_q(sq as u32));
                        }
                    }
                }
                let q_id = single_q
                    .and_then(|_| ri.pointer("/quality/id").and_then(Value::as_u64))
                    .map(|q| q as u32)
                    .unwrap_or(item_id);
                items.push(QualityProfileItem {
                    id: q_id,
                    name: item_name,
                    quality: single_q,
                    items: group_qs,
                    allowed,
                    min_size: ri.get("minSize").and_then(Value::as_f64),
                    max_size: ri.get("maxSize").and_then(Value::as_f64),
                    preferred_size: ri.get("preferredSize").and_then(Value::as_f64),
                });
            }
        }

        let mut format_scores = BTreeMap::new();
        if let Some(fitems) = obj.get("formatItems").and_then(Value::as_array) {
            for fi in fitems {
                let score = fi.get("score").and_then(Value::as_i64).unwrap_or(0) as i32;
                let fid = fi.get("format").and_then(Value::as_u64);
                let fname = fi
                    .get("name")
                    .and_then(Value::as_str)
                    .map(ToOwned::to_owned)
                    .or_else(|| fid.and_then(|id| cf_names_by_id.get(&id).cloned()));
                if let Some(n) = fname {
                    format_scores.insert(n, score);
                }
                if let Some(id_num) = fid {
                    format_scores.insert(id_num.to_string(), score);
                }
            }
        }

        let language = val
            .pointer("/language/id")
            .and_then(Value::as_i64)
            .map(|id| Language::from_arr_id(id as i32));

        Some(Self {
            id,
            name,
            kind,
            upgrade_allowed: obj
                .get("upgradeAllowed")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            cutoff_id: obj.get("cutoff").and_then(Value::as_u64).unwrap_or(0) as u32,
            items,
            min_format_score: obj
                .get("minFormatScore")
                .and_then(Value::as_i64)
                .unwrap_or(0) as i32,
            cutoff_format_score: obj
                .get("cutoffFormatScore")
                .and_then(Value::as_i64)
                .unwrap_or(0) as i32,
            min_upgrade_format_score: obj
                .get("minUpgradeFormatScore")
                .and_then(Value::as_i64)
                .unwrap_or(1) as i32,
            format_scores,
            language,
            source_app: Some(source_app.to_string()),
            quality_definitions: Vec::new(),
        })
    }

    pub fn preset(name: &str, kind: MediaKind) -> Self {
        use ArrQuality::*;
        let is_movie = kind == MediaKind::Movie;
        let qid = |q: ArrQuality| -> u32 {
            if is_movie {
                q.radarr_id()
            } else {
                q.sonarr_id()
            }
        };
        let single = |q: ArrQuality, allowed: bool| QualityProfileItem {
            id: qid(q),
            name: Some(q.title().to_string()),
            quality: Some(q),
            items: Vec::new(),
            allowed,
            min_size: None,
            max_size: None,
            preferred_size: None,
        };
        let group = |id: u32, gname: &str, qs: Vec<ArrQuality>, allowed: bool| QualityProfileItem {
            id,
            name: Some(gname.to_string()),
            quality: None,
            items: qs,
            allowed,
            min_size: None,
            max_size: None,
            preferred_size: None,
        };

        match name.trim().to_ascii_lowercase().as_str() {
            "uhd-remux" | "2160p" | "uhd" => Self {
                id: "preset:uhd-remux".into(),
                name: "uhd-remux".into(),
                kind,
                upgrade_allowed: true,
                cutoff_id: qid(Remux2160p),
                items: vec![
                    single(Bluray1080p, false),
                    group(1001, "WEB 1080p", vec![Webrip1080p, Webdl1080p], true),
                    group(1002, "WEB 2160p", vec![Webrip2160p, Webdl2160p], true),
                    single(Bluray2160p, true),
                    single(Remux2160p, true),
                ],
                min_format_score: 0,
                cutoff_format_score: 2500,
                min_upgrade_format_score: 1,
                format_scores: BTreeMap::new(),
                language: Some(Language::English),
                source_app: None,
                quality_definitions: Vec::new(),
            },
            "hd-bluray-web" | "hd-1080p" => Self {
                id: "preset:hd-bluray-web".into(),
                name: "hd-bluray-web".into(),
                kind,
                upgrade_allowed: true,
                cutoff_id: qid(Bluray1080p),
                items: vec![
                    group(1000, "WEB 720p", vec![Webrip720p, Webdl720p], true),
                    single(Bluray720p, true),
                    group(1001, "WEB 1080p", vec![Webrip1080p, Webdl1080p], true),
                    single(Bluray1080p, true),
                ],
                min_format_score: 0,
                cutoff_format_score: 1600,
                min_upgrade_format_score: 1,
                format_scores: BTreeMap::new(),
                language: Some(Language::English),
                source_app: None,
                quality_definitions: Vec::new(),
            },
            _ => Self {
                id: format!("preset:{name}"),
                name: if name.trim().is_empty() {
                    "default".to_string()
                } else {
                    name.to_string()
                },
                kind,
                upgrade_allowed: true,
                cutoff_id: 1002,
                items: vec![
                    single(Sdtv, false),
                    single(Dvd, false),
                    single(Hdtv720p, true),
                    group(1000, "WEB 720p", vec![Webrip720p, Webdl720p], true),
                    single(Bluray720p, true),
                    single(Hdtv1080p, true),
                    group(1001, "WEB 1080p", vec![Webrip1080p, Webdl1080p], true),
                    single(Bluray1080p, true),
                    single(Remux1080p, true),
                    group(1002, "WEB 2160p", vec![Webrip2160p, Webdl2160p], true),
                    single(Bluray2160p, true),
                    single(Remux2160p, true),
                ],
                min_format_score: 0,
                cutoff_format_score: 1800,
                min_upgrade_format_score: 1,
                format_scores: BTreeMap::new(),
                language: Some(Language::English),
                source_app: None,
                quality_definitions: Vec::new(),
            },
        }
    }
}

/// Delay Profile matching Sonarr v4 / Radarr v5 `DelayProfile.cs`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct DelayProfile {
    pub id: String,
    pub name: String,
    pub kind: MediaKind,
    pub enable_usenet: bool,
    pub enable_torrent: bool,
    pub preferred_protocol: String,
    pub usenet_delay_mins: u32,
    pub torrent_delay_mins: u32,
    pub order: i32,
    #[serde(default)]
    pub bypass_if_highest_quality: bool,
    #[serde(default)]
    pub bypass_if_above_custom_format_score: bool,
    #[serde(default)]
    pub minimum_custom_format_score: i32,
    #[serde(default)]
    pub tags: Vec<String>,
}

impl Default for DelayProfile {
    fn default() -> Self {
        Self {
            id: "default".into(),
            name: "Default".into(),
            kind: MediaKind::Tv,
            enable_usenet: true,
            enable_torrent: true,
            preferred_protocol: "torrent".into(),
            usenet_delay_mins: 0,
            torrent_delay_mins: 0,
            order: i32::MAX,
            bypass_if_highest_quality: true,
            bypass_if_above_custom_format_score: false,
            minimum_custom_format_score: 0,
            tags: Vec::new(),
        }
    }
}

impl DelayProfile {
    pub fn protocol_allowed(&self, protocol: &str) -> bool {
        if protocol.eq_ignore_ascii_case("usenet") {
            self.enable_usenet
        } else {
            self.enable_torrent
        }
    }

    pub fn delay_minutes(&self, protocol: &str) -> u32 {
        if protocol.eq_ignore_ascii_case("usenet") {
            self.usenet_delay_mins
        } else {
            self.torrent_delay_mins
        }
    }

    pub fn from_arr_v3_json(
        val: &Value,
        kind: MediaKind,
        tag_map: &HashMap<u64, String>,
        source_app: &str,
    ) -> Option<Self> {
        let obj = val.as_object()?;
        let id_num = obj.get("id").and_then(Value::as_u64).unwrap_or(1);
        let tags: Vec<String> = obj
            .get("tags")
            .and_then(Value::as_array)
            .map(|a| {
                a.iter()
                    .filter_map(|t| t.as_u64().and_then(|id| tag_map.get(&id).cloned()))
                    .collect()
            })
            .unwrap_or_default();
        Some(Self {
            id: format!("{source_app}:{id_num}"),
            name: format!("Delay Profile #{id_num}"),
            kind,
            enable_usenet: obj
                .get("enableUsenet")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            enable_torrent: obj
                .get("enableTorrent")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            preferred_protocol: obj
                .get("preferredProtocol")
                .and_then(Value::as_str)
                .unwrap_or("torrent")
                .to_ascii_lowercase(),
            usenet_delay_mins: obj.get("usenetDelay").and_then(Value::as_u64).unwrap_or(0) as u32,
            torrent_delay_mins: obj.get("torrentDelay").and_then(Value::as_u64).unwrap_or(0) as u32,
            order: obj.get("order").and_then(Value::as_i64).unwrap_or(100) as i32,
            bypass_if_highest_quality: obj
                .get("bypassIfHighestQuality")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            bypass_if_above_custom_format_score: obj
                .get("bypassIfAboveCustomFormatScore")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            minimum_custom_format_score: obj
                .get("minimumCustomFormatScore")
                .and_then(Value::as_i64)
                .unwrap_or(0) as i32,
            tags,
        })
    }

    /// Mirrors `DelayProfileService.BestForTags`: tagged profile with lowest `order`, else untagged default.
    pub fn best_for_tags<'a>(profiles: &'a [Self], item_tags: &[String]) -> &'a Self {
        let mut tagged: Vec<&Self> = profiles
            .iter()
            .filter(|p| !p.tags.is_empty() && p.tags.iter().any(|t| item_tags.contains(t)))
            .collect();
        tagged.sort_by_key(|p| p.order);
        if let Some(best) = tagged.first() {
            return best;
        }
        profiles
            .iter()
            .filter(|p| p.tags.is_empty())
            .min_by_key(|p| p.order)
            .unwrap_or_else(|| {
                static DEFAULT_PROFILE: std::sync::OnceLock<DelayProfile> =
                    std::sync::OnceLock::new();
                DEFAULT_PROFILE.get_or_init(DelayProfile::default)
            })
    }
}

/// Release Profile matching Sonarr v4 / Radarr v5 `ReleaseProfile.cs` + `TermMatcherService.cs`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ReleaseProfile {
    pub id: String,
    pub name: String,
    pub kind: MediaKindDefaultWrapper,
    pub enabled: bool,
    #[serde(default)]
    pub required: Vec<String>,
    #[serde(default)]
    pub ignored: Vec<String>,
    #[serde(default)]
    pub air_date_restriction: bool,
    #[serde(default)]
    pub air_date_grace_period_hours: i32,
    #[serde(default)]
    pub allow_season_pack_without_all_episodes_aired: bool,
    #[serde(default)]
    pub indexer_ids: Vec<String>,
    #[serde(default)]
    pub tags: Vec<String>,
    #[serde(default)]
    pub excluded_tags: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MediaKindDefaultWrapper(pub MediaKind);

impl Default for MediaKindDefaultWrapper {
    fn default() -> Self {
        Self(MediaKind::Tv)
    }
}

impl ReleaseProfile {
    pub fn applies_to(&self, item_tags: &[String], indexer_id: &str) -> bool {
        if !self.enabled {
            return false;
        }
        if !self.indexer_ids.is_empty() && !self.indexer_ids.iter().any(|i| i == indexer_id) {
            return false;
        }
        if !self.excluded_tags.is_empty()
            && self.excluded_tags.iter().any(|t| item_tags.contains(t))
        {
            return false;
        }
        self.tags.is_empty() || self.tags.iter().any(|t| item_tags.contains(t))
    }

    /// Mirrors `TermMatcherService`: supports `/regex/i` or case-insensitive substring match.
    pub fn term_matches(term: &str, release_title: &str) -> bool {
        let t = term.trim();
        if t.is_empty() {
            return false;
        }
        if t.starts_with('/') && t.len() >= 2 {
            if let Some(last_slash) = t[1..].rfind('/') {
                let pat = &t[1..1 + last_slash];
                let flags = &t[2 + last_slash..];
                let regex_pat = if flags.contains('i') {
                    format!("(?i){pat}")
                } else {
                    pat.to_string()
                };
                if let Ok(re) = Regex::new(&regex_pat) {
                    return re.is_match(release_title);
                }
            }
        }
        release_title
            .to_ascii_lowercase()
            .contains(&t.to_ascii_lowercase())
    }

    pub fn from_arr_v3_json(
        val: &Value,
        kind: MediaKind,
        tag_map: &HashMap<u64, String>,
        source_app: &str,
    ) -> Option<Self> {
        let obj = val.as_object()?;
        let id_num = obj.get("id").and_then(Value::as_u64).unwrap_or(1);
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .unwrap_or_else(|| format!("Release Profile #{id_num}"));
        let parse_terms = |k: &str| -> Vec<String> {
            obj.get(k)
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(Value::as_str)
                        .map(|s| s.trim().to_string())
                        .filter(|s| !s.is_empty())
                        .collect()
                })
                .or_else(|| {
                    obj.get(k).and_then(Value::as_str).map(|s| {
                        s.split([',', '\n'])
                            .map(|p| p.trim().to_string())
                            .filter(|p| !p.is_empty())
                            .collect()
                    })
                })
                .unwrap_or_default()
        };
        let resolve_tags = |k: &str| -> Vec<String> {
            obj.get(k)
                .and_then(Value::as_array)
                .map(|a| {
                    a.iter()
                        .filter_map(|t| t.as_u64().and_then(|id| tag_map.get(&id).cloned()))
                        .collect()
                })
                .unwrap_or_default()
        };
        let indexer_ids = obj
            .get("indexerId")
            .and_then(Value::as_u64)
            .filter(|&n| n > 0)
            .map(|n| vec![n.to_string()])
            .unwrap_or_default();

        Some(Self {
            id: format!("{source_app}:{id_num}"),
            name,
            kind: MediaKindDefaultWrapper(kind),
            enabled: obj.get("enabled").and_then(Value::as_bool).unwrap_or(true),
            required: parse_terms("required"),
            ignored: parse_terms("ignored"),
            air_date_restriction: obj
                .get("airDateRestriction")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            air_date_grace_period_hours: obj
                .get("airDateGracePeriod")
                .and_then(Value::as_i64)
                .unwrap_or(0) as i32,
            allow_season_pack_without_all_episodes_aired: obj
                .get("allowSeasonPackWithoutAllEpisodesAired")
                .and_then(Value::as_bool)
                .unwrap_or(false),
            indexer_ids,
            tags: resolve_tags("tags"),
            excluded_tags: resolve_tags("excludedTags"),
        })
    }
}

/// Compare two revisions safely in a profile context.
pub fn compare_quality_and_revision(
    profile: &ArrQualityProfile,
    left_q: ArrQuality,
    left_rev: Revision,
    right_q: ArrQuality,
    right_rev: Revision,
    proper_pref: crate::quality::ProperDownloadTypes,
) -> Ordering {
    let q_cmp = profile.compare_quality(left_q, right_q);
    if q_cmp != Ordering::Equal || proper_pref == crate::quality::ProperDownloadTypes::DoNotPrefer {
        return q_cmp;
    }
    left_rev.cmp(&right_rev)
}
