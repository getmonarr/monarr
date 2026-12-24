use crate::custom_formats::{CanonicalCustomFormat, CustomFormat};
use crate::quality::{ArrQuality, Language, QualityDefinition, Revision};
use crate::QualityProfile as LegacyQualityProfile;
use monarr_core::MediaKind;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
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
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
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

    /// Resolve a single Custom Format's score using canonical lookup precedence:
    /// `cf.id` -> `cf.trash_id` (explicit or `trash:<kind>:<tid>` suffix) -> `cf.name` -> `cf.default_score` -> `0`.
    pub fn score_for_custom_format(&self, cf: &CustomFormat, trash_id: Option<&str>) -> i32 {
        // Snapshot imports explicitly approve local IDs. A later format must
        // not inherit a score by alias, name or provider default.
        if self.id.starts_with("bundle:")
            && matches!(
                self.source_app.as_deref(),
                Some("profilarr" | "configarr" | "dictionarry")
            )
        {
            return self.format_scores.get(&cf.id).copied().unwrap_or(0);
        }
        let inferred_tid = cf
            .id
            .strip_prefix("trash:movie:")
            .or_else(|| cf.id.strip_prefix("trash:tv:"))
            .or_else(|| cf.id.strip_prefix("trash:music:"))
            .or_else(|| cf.id.strip_prefix("trash:book:"))
            .or_else(|| cf.id.strip_prefix("trash:audiobook:"))
            .or_else(|| cf.id.strip_prefix("trash:comic:"))
            .or_else(|| cf.id.strip_prefix("trash:manga:"))
            .or_else(|| cf.id.strip_prefix("dictionarry:movie:"))
            .or_else(|| cf.id.strip_prefix("dictionarry:tv:"))
            .or_else(|| cf.id.strip_prefix("dictionarry:music:"))
            .or_else(|| cf.id.strip_prefix("dictionarry:book:"))
            .or_else(|| cf.id.strip_prefix("dictionarry:audiobook:"))
            .or_else(|| cf.id.strip_prefix("dictionarry:comic:"))
            .or_else(|| cf.id.strip_prefix("dictionarry:manga:"))
            .or(trash_id);
        self.format_scores
            .get(&cf.id)
            .or_else(|| trash_id.and_then(|t| self.format_scores.get(t)))
            .or_else(|| inferred_tid.and_then(|t| self.format_scores.get(t)))
            .or_else(|| self.format_scores.get(&cf.name))
            .copied()
            .or(cf.default_score)
            .unwrap_or(0)
    }

    /// Mirrors `QualityProfile.CalculateCustomFormatScore`.
    pub fn calculate_custom_format_score(&self, matched: &[&CustomFormat]) -> i32 {
        matched
            .iter()
            .map(|cf| self.score_for_custom_format(cf, None))
            .sum()
    }

    /// Custom Format cutoff score adjusted for comparisons against individual
    /// files on disk. Positive scores from pack-only `ReleaseType` formats
    /// (`SeasonPack` / `MultiSeasonPack`) can never be matched by an individual
    /// on-disk episode file and inflate `cutoff_format_score` artificially.
    pub fn effective_disk_cutoff_format_score(&self, custom_formats: &[CustomFormat]) -> i32 {
        // Pack-only release types (SeasonPack / MultiSeasonPack) are mutually exclusive,
        // so take the maximum positive pack-only bonus rather than summing them.
        let pack_only_bonus: i32 = custom_formats
            .iter()
            .filter(|cf| cf.is_pack_only_release_type())
            .map(|cf| self.score_for_custom_format(cf, None).max(0))
            .max()
            .unwrap_or(0);
        if pack_only_bonus > 0 && self.cutoff_format_score >= pack_only_bonus {
            self.cutoff_format_score - pack_only_bonus
        } else {
            self.cutoff_format_score
        }
    }

    /// Calculate score for canonical Custom Formats carrying explicit `trash_id`.
    pub fn calculate_custom_format_score_canonical(
        &self,
        matched: &[&CanonicalCustomFormat],
    ) -> i32 {
        matched
            .iter()
            .map(|cf| self.score_for_custom_format(&cf.format, cf.trash_id.as_deref()))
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

    /// Normalize canonical `ArrQualityProfile`, ARR v3 JSON, legacy `QualityProfile`, or partial UI payloads
    /// into a validated canonical `ArrQualityProfile`.
    pub fn from_canonical_or_legacy_json(
        val: &Value,
        id: &str,
        name: &str,
        kind: MediaKind,
    ) -> Result<Self, String> {
        let obj = val
            .as_object()
            .ok_or_else(|| "quality profile JSON must be an object".to_string())?;

        let resolved_name = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(name)
            .to_string();
        let effective_name = if resolved_name.trim().is_empty() {
            "default".to_string()
        } else {
            resolved_name
        };
        let resolved_id = if !id.trim().is_empty() {
            id.trim().to_string()
        } else {
            obj.get("id")
                .and_then(Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .unwrap_or_else(|| format!("profile:{}:{}", kind.as_str(), effective_name))
        };

        // 1. Canonical fast path
        if let Ok(mut qp) = serde_json::from_value::<ArrQualityProfile>(val.clone()) {
            qp.id = resolved_id;
            if qp.name.trim().is_empty() {
                qp.name = effective_name.clone();
            }
            qp.kind = kind;
            if qp.items.is_empty() {
                qp.items = Self::preset(&qp.name, kind).items;
            }
            qp.ensure_valid_cutoff();
            return Ok(qp);
        }

        // 2. ARR v3 camelCase shape (only when payload is pure v3, not mixed UI/canonical snake_case or string cutoff)
        let looks_arr_v3 = obj.contains_key("upgradeAllowed")
            || obj.contains_key("formatItems")
            || obj.contains_key("minFormatScore")
            || obj
                .get("items")
                .and_then(Value::as_array)
                .is_some_and(|arr| arr.iter().any(|it| it.pointer("/quality/id").is_some()));
        let has_canonical_or_ui_fields = obj.contains_key("cutoff_id")
            || obj.contains_key("min_format_score")
            || obj.contains_key("format_scores")
            || obj.contains_key("upgrade_allowed")
            || obj.get("cutoff").is_some_and(Value::is_string);
        if looks_arr_v3 && !has_canonical_or_ui_fields {
            let mut qp = Self::from_arr_v3_json(val, kind, &HashMap::new(), "arr_import")
                .ok_or_else(|| "invalid ARR v3 quality profile payload".to_string())?;
            qp.id = resolved_id;
            qp.name = effective_name;
            if qp.items.is_empty() {
                qp.items = Self::preset(&qp.name, kind).items;
            }
            qp.ensure_valid_cutoff();
            return Ok(qp);
        }

        // 3. Legacy `monarr_scoring::QualityProfile` shape
        if let Ok(legacy) = serde_json::from_value::<LegacyQualityProfile>(val.clone()) {
            let mut qp = Self::preset(&effective_name, kind);
            qp.id = resolved_id;
            qp.name = effective_name;
            qp.min_format_score = legacy.min_score;
            qp.cutoff_format_score = legacy.cutoff_score;
            qp.min_upgrade_format_score = 1;
            qp.upgrade_allowed = true;
            if !legacy.allowed_resolutions.is_empty() {
                for item in &mut qp.items {
                    let res_px = item
                        .quality
                        .map(|q| q.resolution_px())
                        .or_else(|| item.items.first().map(|q| q.resolution_px()))
                        .unwrap_or(0);
                    item.allowed = legacy.allowed_resolutions.iter().any(|r| {
                        let target = match r {
                            crate::Resolution::Unknown => 0,
                            crate::Resolution::R480p => 480,
                            crate::Resolution::R576p => 576,
                            crate::Resolution::R720p => 720,
                            crate::Resolution::R1080p => 1080,
                            crate::Resolution::R2160p => 2160,
                        };
                        res_px == target
                    });
                }
            }
            for cf_rule in legacy.custom_formats {
                qp.format_scores.insert(cf_rule.name, cf_rule.score);
            }
            qp.ensure_valid_cutoff();
            return Ok(qp);
        }

        // 4. Partial UI / mixed snake_case + camelCase object
        let mut qp = Self::preset(&effective_name, kind);
        qp.id = resolved_id;
        qp.name = effective_name;
        if let Some(up) = obj
            .get("upgrade_allowed")
            .or_else(|| obj.get("upgradeAllowed"))
            .and_then(Value::as_bool)
        {
            qp.upgrade_allowed = up;
        }
        if let Some(v) = obj
            .get("min_format_score")
            .or_else(|| obj.get("minFormatScore"))
            .or_else(|| obj.get("min_score"))
            .and_then(Value::as_i64)
        {
            qp.min_format_score = v as i32;
        }
        if let Some(v) = obj
            .get("cutoff_format_score")
            .or_else(|| obj.get("cutoffFormatScore"))
            .or_else(|| obj.get("cutoff_score"))
            .and_then(Value::as_i64)
        {
            qp.cutoff_format_score = v as i32;
        }
        if let Some(v) = obj
            .get("min_upgrade_format_score")
            .or_else(|| obj.get("minUpgradeFormatScore"))
            .and_then(Value::as_i64)
        {
            qp.min_upgrade_format_score = v as i32;
        }
        if let Some(scores) = obj
            .get("format_scores")
            .or_else(|| obj.get("formatScores"))
            .and_then(Value::as_object)
        {
            for (k, v) in scores {
                if let Some(s) = v.as_i64().and_then(|n| i32::try_from(n).ok()) {
                    qp.format_scores.insert(k.clone(), s);
                }
            }
        }
        if let Some(raw_items) = obj.get("items").and_then(Value::as_array) {
            if !raw_items.is_empty() {
                let mut parsed_items = Vec::new();
                for ri in raw_items {
                    if let Ok(item) = serde_json::from_value::<QualityProfileItem>(ri.clone()) {
                        parsed_items.push(item);
                    }
                }
                if !parsed_items.is_empty() {
                    qp.items = parsed_items;
                }
            }
        }
        if let Some(cutoff_val) = obj.get("cutoff_id").or_else(|| obj.get("cutoff")) {
            if let Some(cid) = cutoff_val.as_u64() {
                qp.cutoff_id = cid as u32;
            } else if let Some(cname) = cutoff_val.as_str() {
                if let Some(found) = qp.find_item_id_by_name(cname) {
                    qp.cutoff_id = found;
                }
            }
        }
        if let Some(lang_val) = obj.get("language") {
            if let Some(ls) = lang_val.as_str() {
                qp.language = Some(Language::from_name(ls));
            } else if let Some(lid) = lang_val.get("id").and_then(Value::as_i64) {
                qp.language = Some(Language::from_arr_id(lid as i32));
            }
        }
        qp.source_app = obj
            .get("source_app")
            .and_then(Value::as_str)
            .map(ToOwned::to_owned)
            .or(qp.source_app);
        qp.ensure_valid_cutoff();
        Ok(qp)
    }

    fn find_item_id_by_name(&self, name: &str) -> Option<u32> {
        let needle = name.trim();
        if needle.is_empty() {
            return None;
        }
        if let Ok(num) = needle.parse::<u32>() {
            return Some(num);
        }
        for item in &self.items {
            if item
                .name
                .as_deref()
                .is_some_and(|n| n.eq_ignore_ascii_case(needle))
            {
                return Some(item.id);
            }
            if let Some(q) = item.quality {
                if q.title().eq_ignore_ascii_case(needle) || ArrQuality::from_name(needle) == q {
                    return Some(item.id);
                }
            }
            if item
                .items
                .iter()
                .any(|q| q.title().eq_ignore_ascii_case(needle))
            {
                return Some(item.id);
            }
        }
        None
    }

    /// Ensure `cutoff_id` references an existing item/group; otherwise pick the highest allowed item.
    pub fn ensure_valid_cutoff(&mut self) {
        let valid = self.cutoff_id > 0 && self.get_cutoff_index().index >= 0;
        if !valid {
            self.cutoff_id = self
                .items
                .iter()
                .rev()
                .find(|it| it.allowed)
                .or_else(|| self.items.last())
                .map(|it| it.id)
                .unwrap_or(0);
        }
    }

    /// Serialize canonical `ArrQualityProfile` into Sonarr v4 / Radarr v5 `/api/v3/qualityprofile` JSON,
    /// properly discriminating quality groups vs singles and hydrating `formatItems`.
    pub fn to_arr_v3_json(&self, compat_id: u64, cfs: &[(u64, &CustomFormat)]) -> Value {
        let items: Vec<Value> = self
            .items
            .iter()
            .map(|it| {
                if it.quality.is_none() || !it.items.is_empty() {
                    let sub: Vec<Value> = it
                        .items
                        .iter()
                        .map(|q| {
                            let qid = self.lookup_id(*q);
                            json!({
                                "quality": {
                                    "id": qid,
                                    "name": q.title(),
                                    "source": q.source(),
                                    "resolution": q.resolution_px(),
                                },
                                "items": [],
                                "allowed": it.allowed
                            })
                        })
                        .collect();
                    json!({
                        "id": it.id,
                        "name": it.name.clone().unwrap_or_else(|| format!("Group {}", it.id)),
                        "items": sub,
                        "allowed": it.allowed,
                    })
                } else {
                    let q = it.quality.unwrap_or(ArrQuality::Unknown);
                    let qid = self.lookup_id(q);
                    json!({
                        "id": qid,
                        "quality": {
                            "id": qid,
                            "name": q.title(),
                            "source": q.source(),
                            "resolution": q.resolution_px(),
                        },
                        "items": [],
                        "allowed": it.allowed,
                    })
                }
            })
            .collect();

        let format_items: Vec<Value> = cfs
            .iter()
            .map(|(cf_compat_id, cf)| {
                let score = self.score_for_custom_format(cf, None);
                json!({
                    "format": cf_compat_id,
                    "name": cf.name,
                    "score": score,
                })
            })
            .collect();

        let lang = self.language.unwrap_or(Language::Any);
        json!({
            "id": compat_id,
            "name": self.name,
            "upgradeAllowed": self.upgrade_allowed,
            "cutoff": self.cutoff_id,
            "items": items,
            "minFormatScore": self.min_format_score,
            "cutoffFormatScore": self.cutoff_format_score,
            "minUpgradeFormatScore": self.min_upgrade_format_score,
            "formatItems": format_items,
            "language": {
                "id": lang.to_arr_id(),
                "name": lang.arr_name(),
            },
        })
    }

    /// Parse a TRaSH Guides `docs/json/{radarr,sonarr}/quality-profiles/*.json` definition.
    pub fn from_trash_profile_json(
        val: &Value,
        kind: MediaKind,
        cf_by_trash_id: &HashMap<String, &CanonicalCustomFormat>,
        score_set_override: Option<&str>,
    ) -> Result<Self, String> {
        let obj = val
            .as_object()
            .ok_or_else(|| "TRaSH quality profile JSON must be an object".to_string())?;
        let name = obj
            .get("name")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .ok_or_else(|| "TRaSH quality profile missing 'name'".to_string())?
            .to_string();
        let trash_id = obj
            .get("trash_id")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty());
        let id = trash_id
            .map(|tid| format!("trash:{}:{tid}", kind.as_str()))
            .unwrap_or_else(|| {
                format!(
                    "trash:{}:{}",
                    kind.as_str(),
                    name.to_ascii_lowercase().replace(' ', "-")
                )
            });

        let score_set = score_set_override
            .or_else(|| obj.get("trash_score_set").and_then(Value::as_str))
            .map(str::trim)
            .filter(|s| !s.is_empty());

        let is_movie = kind == MediaKind::Movie;
        let qid = |q: ArrQuality| -> u32 {
            if is_movie {
                q.radarr_id()
            } else {
                q.sonarr_id()
            }
        };

        let mut items = Vec::new();
        let mut next_group_id = 1000u32;
        if let Some(raw_items) = obj.get("items").and_then(Value::as_array) {
            for ri in raw_items {
                let item_name = ri
                    .get("name")
                    .and_then(Value::as_str)
                    .map(str::trim)
                    .unwrap_or("");
                if item_name.is_empty() {
                    continue;
                }
                let allowed = ri.get("allowed").and_then(Value::as_bool).unwrap_or(false);
                if let Some(sub_names) = ri.get("items").and_then(Value::as_array) {
                    let sub_qs: Vec<ArrQuality> = sub_names
                        .iter()
                        .filter_map(Value::as_str)
                        .map(ArrQuality::from_name)
                        .filter(|q| *q != ArrQuality::Unknown)
                        .collect();
                    let gid = next_group_id;
                    next_group_id += 1;
                    items.push(QualityProfileItem {
                        id: gid,
                        name: Some(item_name.to_string()),
                        quality: None,
                        items: sub_qs,
                        allowed,
                        min_size: None,
                        max_size: None,
                        preferred_size: None,
                    });
                } else {
                    let q = ArrQuality::from_name(item_name);
                    if q != ArrQuality::Unknown || item_name.eq_ignore_ascii_case("unknown") {
                        items.push(QualityProfileItem {
                            id: qid(q),
                            name: Some(q.title().to_string()),
                            quality: Some(q),
                            items: Vec::new(),
                            allowed,
                            min_size: None,
                            max_size: None,
                            preferred_size: None,
                        });
                    }
                }
            }
        }
        // Canonical ArrQualityProfile ordering is lowest -> highest so higher index = better quality.
        // Respect explicit `quality_sort` (`"top"` = highest-first, `"bottom"` = lowest-first);
        // when absent on legacy TRaSH JSON, compare canonical ArrQuality rank (handles DVD/CAM/Unknown
        // and same-resolution tiers like Remux-1080p > Bluray-1080p > WEB 1080p > HDTV-1080p).
        if items.len() >= 2 {
            let quality_sort = obj
                .get("quality_sort")
                .and_then(Value::as_str)
                .map(|s| s.trim().to_ascii_lowercase());
            match quality_sort.as_deref() {
                Some("bottom") => {}
                Some("top") => items.reverse(),
                _ => {
                    let first_rank = items
                        .first()
                        .and_then(|it| {
                            it.quality.or_else(|| {
                                it.items.iter().copied().max_by_key(|q| q.canonical_rank())
                            })
                        })
                        .map(|q| q.canonical_rank())
                        .unwrap_or(0);
                    let last_rank = items
                        .last()
                        .and_then(|it| {
                            it.quality.or_else(|| {
                                it.items.iter().copied().max_by_key(|q| q.canonical_rank())
                            })
                        })
                        .map(|q| q.canonical_rank())
                        .unwrap_or(0);
                    if first_rank > last_rank {
                        items.reverse();
                    }
                }
            }
        }
        if items.is_empty() {
            items = Self::preset(&name, kind).items;
        }

        let mut format_scores = BTreeMap::new();
        if let Some(fitems) = obj.get("formatItems").and_then(Value::as_object) {
            for (_cf_name, tid_val) in fitems {
                if let Some(tid) = tid_val.as_str() {
                    if let Some(cf) = cf_by_trash_id.get(tid) {
                        let score = cf.score_for_set(score_set).unwrap_or(0);
                        format_scores.insert(cf.format.id.clone(), score);
                    } else {
                        format_scores.insert(format!("trash:{}:{tid}", kind.as_str()), 0);
                    }
                }
            }
        }

        let language = obj
            .get("language")
            .and_then(|lv| {
                lv.as_str().map(Language::from_name).or_else(|| {
                    lv.get("name")
                        .and_then(Value::as_str)
                        .map(Language::from_name)
                })
            })
            .or(Some(Language::Any));

        let mut qp = Self {
            id,
            name,
            kind,
            upgrade_allowed: obj
                .get("upgradeAllowed")
                .and_then(Value::as_bool)
                .unwrap_or(true),
            cutoff_id: 0,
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
            source_app: Some("TRaSH-Guides".to_string()),
            quality_definitions: Vec::new(),
        };

        if let Some(cutoff_str) = obj.get("cutoff").and_then(Value::as_str) {
            if let Some(cid) = qp.find_item_id_by_name(cutoff_str) {
                qp.cutoff_id = cid;
            }
        } else if let Some(cid) = obj.get("cutoff").and_then(Value::as_u64) {
            qp.cutoff_id = cid as u32;
        }
        qp.ensure_valid_cutoff();
        Ok(qp)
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

type JsonMap = serde_json::Map<String, Value>;

/// Reads a field by its Monarr name or its Sonarr/Radarr name. `null` counts as missing.
fn either<'a>(obj: &'a JsonMap, name: &str, arr_name: &str) -> Option<&'a Value> {
    obj.get(name)
        .filter(|v| !v.is_null())
        .or_else(|| obj.get(arr_name).filter(|v| !v.is_null()))
}

fn bool_or(obj: &JsonMap, name: &str, arr_name: &str, default: bool) -> Result<bool, String> {
    either(obj, name, arr_name).map_or(Ok(default), |v| {
        v.as_bool()
            .ok_or_else(|| format!("'{arr_name}' must be true or false"))
    })
}

fn int_or_zero<T: TryFrom<i64> + Default>(
    obj: &JsonMap,
    name: &str,
    arr_name: &str,
) -> Result<T, String> {
    either(obj, name, arr_name).map_or(Ok(T::default()), |v| {
        v.as_i64()
            .and_then(|n| T::try_from(n).ok())
            .ok_or_else(|| format!("'{arr_name}' must be a whole number in range"))
    })
}

/// Tag labels from labels or numeric tag ids. An id without a label stays as text: the profile
/// then matches nothing, where dropping the tag would apply it to every item.
fn tag_labels(
    obj: &JsonMap,
    name: &str,
    arr_name: &str,
    labels_by_id: &HashMap<u64, String>,
) -> Result<Vec<String>, String> {
    let Some(raw) = either(obj, name, arr_name) else {
        return Ok(Vec::new());
    };
    raw.as_array()
        .ok_or_else(|| format!("'{arr_name}' must be a list"))?
        .iter()
        .map(|tag| match (tag.as_u64(), tag.as_str()) {
            (Some(id), _) => Ok(labels_by_id
                .get(&id)
                .cloned()
                .unwrap_or_else(|| id.to_string())),
            (None, Some(label)) => Ok(label.to_string()),
            _ => Err(format!("'{arr_name}' must hold tag ids or labels")),
        })
        .collect()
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

/// Return true for canonical Usenet protocol aliases (`"usenet"` or `"nzb"`).
pub fn is_usenet_protocol(protocol: &str) -> bool {
    protocol.eq_ignore_ascii_case("usenet") || protocol.eq_ignore_ascii_case("nzb")
}

impl DelayProfile {
    pub fn protocol_allowed(&self, protocol: &str) -> bool {
        if is_usenet_protocol(protocol) {
            self.enable_usenet
        } else {
            self.enable_torrent
        }
    }

    pub fn delay_minutes(&self, protocol: &str) -> u32 {
        if is_usenet_protocol(protocol) {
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

    /// Reads a stored or submitted profile with Monarr or Sonarr/Radarr field names. The identity
    /// and the order come from the row, because that is what a reorder changes.
    pub fn from_row_json(
        val: &Value,
        id: &str,
        name: &str,
        kind: MediaKind,
        order: i32,
        labels_by_id: &HashMap<u64, String>,
    ) -> Result<Self, String> {
        let obj = val
            .as_object()
            .ok_or_else(|| "delay profile must be a JSON object".to_string())?;
        let preferred_protocol = match either(obj, "preferred_protocol", "preferredProtocol") {
            None => "torrent".to_string(),
            Some(v) => v
                .as_str()
                .map(|p| p.trim().to_ascii_lowercase())
                .filter(|p| matches!(p.as_str(), "" | "unknown" | "torrent" | "usenet" | "nzb"))
                .ok_or_else(|| "'preferredProtocol' must be usenet or torrent".to_string())?,
        };
        Ok(Self {
            id: id.to_string(),
            name: name.to_string(),
            kind,
            enable_usenet: bool_or(obj, "enable_usenet", "enableUsenet", true)?,
            enable_torrent: bool_or(obj, "enable_torrent", "enableTorrent", true)?,
            preferred_protocol,
            usenet_delay_mins: int_or_zero(obj, "usenet_delay_mins", "usenetDelay")?,
            torrent_delay_mins: int_or_zero(obj, "torrent_delay_mins", "torrentDelay")?,
            order,
            bypass_if_highest_quality: bool_or(
                obj,
                "bypass_if_highest_quality",
                "bypassIfHighestQuality",
                false,
            )?,
            bypass_if_above_custom_format_score: bool_or(
                obj,
                "bypass_if_above_custom_format_score",
                "bypassIfAboveCustomFormatScore",
                false,
            )?,
            minimum_custom_format_score: int_or_zero(
                obj,
                "minimum_custom_format_score",
                "minimumCustomFormatScore",
            )?,
            tags: tag_labels(obj, "tags", "tags", labels_by_id)?,
        })
    }

    /// Mirrors `DelayProfileService.BestForTags`: tagged profile with lowest `order`, else untagged default.
    pub fn best_for_tags<'a>(profiles: &'a [Self], item_tags: &[String]) -> &'a Self {
        let matches_tag = |tag: &str| {
            let needle = tag.trim();
            !needle.is_empty()
                && item_tags
                    .iter()
                    .any(|it| it.trim().eq_ignore_ascii_case(needle))
        };
        let mut tagged: Vec<&Self> = profiles
            .iter()
            .filter(|p| !p.tags.is_empty() && p.tags.iter().any(|t| matches_tag(t)))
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
        let matches_tag = |tag: &str| {
            let needle = tag.trim();
            !needle.is_empty()
                && item_tags
                    .iter()
                    .any(|it| it.trim().eq_ignore_ascii_case(needle))
        };
        if !self.excluded_tags.is_empty() && self.excluded_tags.iter().any(|t| matches_tag(t)) {
            return false;
        }
        self.tags.is_empty() || self.tags.iter().any(|t| matches_tag(t))
    }

    /// Mirrors `TermMatcherService`: supports `/regex/i` or case-insensitive substring match.
    /// Uses the cached, size-bounded regex compiler (with safe `fancy_regex` fallback for lookarounds).
    pub fn term_matches(term: &str, release_title: &str) -> bool {
        let t = term.trim();
        if t.is_empty() {
            return false;
        }
        if t.starts_with('/') && t.len() >= 2 {
            if let Some(last_slash) = t[1..].rfind('/') {
                let pat = &t[1..1 + last_slash];
                let flags = &t[2 + last_slash..];
                let matched = if flags.contains('i') {
                    crate::custom_formats::ci_regex_is_match(pat, release_title)
                } else {
                    crate::custom_formats::ci_regex_is_match(&format!("(?-i:{pat})"), release_title)
                };
                return matched;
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

    /// Reads a stored or submitted profile with Monarr or Sonarr/Radarr field names. The identity
    /// and the enabled flag come from the row.
    pub fn from_row_json(
        val: &Value,
        id: &str,
        name: &str,
        kind: MediaKind,
        enabled: bool,
        labels_by_id: &HashMap<u64, String>,
    ) -> Result<Self, String> {
        let obj = val
            .as_object()
            .ok_or_else(|| "release profile must be a JSON object".to_string())?;
        let terms = |key: &str| -> Result<Vec<String>, String> {
            let raw: Vec<&str> = match obj.get(key) {
                None | Some(Value::Null) => Vec::new(),
                Some(Value::String(list)) => list.split([',', '\n']).collect(),
                Some(Value::Array(list)) => {
                    list.iter()
                        .map(Value::as_str)
                        .collect::<Option<_>>()
                        .ok_or_else(|| format!("'{key}' must hold text terms"))?
                }
                Some(_) => return Err(format!("'{key}' must be a list of terms")),
            };
            Ok(raw
                .into_iter()
                .map(|t| t.trim().to_string())
                .filter(|t| !t.is_empty())
                .collect())
        };
        let indexer_ids = match either(obj, "indexer_ids", "indexerIds") {
            Some(ids) => serde_json::from_value(ids.clone())
                .map_err(|_| "'indexer_ids' must be a list of indexer ids".to_string())?,
            None => match int_or_zero::<u32>(obj, "indexer_id", "indexerId")? {
                0 => Vec::new(),
                n => vec![n.to_string()],
            },
        };
        Ok(Self {
            id: id.to_string(),
            name: name.to_string(),
            kind: MediaKindDefaultWrapper(kind),
            enabled,
            required: terms("required")?,
            ignored: terms("ignored")?,
            air_date_restriction: bool_or(
                obj,
                "air_date_restriction",
                "airDateRestriction",
                false,
            )?,
            air_date_grace_period_hours: int_or_zero(
                obj,
                "air_date_grace_period_hours",
                "airDateGracePeriod",
            )?,
            allow_season_pack_without_all_episodes_aired: bool_or(
                obj,
                "allow_season_pack_without_all_episodes_aired",
                "allowSeasonPackWithoutAllEpisodesAired",
                false,
            )?,
            indexer_ids,
            tags: tag_labels(obj, "tags", "tags", labels_by_id)?,
            excluded_tags: tag_labels(obj, "excluded_tags", "excludedTags", labels_by_id)?,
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::custom_formats::{CustomFormatSpecKind, CustomFormatSpecification};

    #[test]
    fn canonical_and_legacy_json_normalize_and_roundtrip_arr_v3() {
        let legacy = json!({
            "name": "Legacy 1080p",
            "min_score": 100,
            "cutoff_score": 1500,
            "allowed_resolutions": ["r1080p"],
            "custom_formats": [
                { "name": "TrueHD ATMOS", "pattern": "truehd", "score": 500, "required": false, "banned": false }
            ]
        });
        let qp = ArrQualityProfile::from_canonical_or_legacy_json(
            &legacy,
            "prof-1",
            "Legacy 1080p",
            MediaKind::Movie,
        )
        .unwrap();
        assert_eq!(qp.id, "prof-1");
        assert_eq!(qp.min_format_score, 100);
        assert_eq!(qp.cutoff_format_score, 1500);
        assert!(qp.is_quality_allowed(ArrQuality::Bluray1080p));
        assert!(!qp.is_quality_allowed(ArrQuality::Bluray720p));
        assert_eq!(qp.format_scores.get("TrueHD ATMOS"), Some(&500));

        // Partial UI payload with string cutoff and camelCase fields
        let ui_partial = json!({
            "name": "UI 720p First",
            "cutoff": "Bluray-720p",
            "minFormatScore": 50,
            "cutoffFormatScore": 1200,
            "minUpgradeFormatScore": 25,
            "upgradeAllowed": true,
            "format_scores": { "trash:movie:abc": 750 }
        });
        let ui_qp = ArrQualityProfile::from_canonical_or_legacy_json(
            &ui_partial,
            "ui-1",
            "UI 720p First",
            MediaKind::Movie,
        )
        .unwrap();
        assert_eq!(ui_qp.cutoff_id, ArrQuality::Bluray720p.radarr_id());
        assert_eq!(ui_qp.min_upgrade_format_score, 25);

        let cf = CustomFormat {
            id: "trash:movie:abc".into(),
            name: "DV Boost".into(),
            include_when_renaming: false,
            specifications: vec![crate::custom_formats::CustomFormatSpecification {
                name: "DV".into(),
                negate: false,
                required: false,
                spec: CustomFormatSpecKind::ReleaseTitle {
                    pattern: "\\bDV\\b".into(),
                },
            }],
            default_score: Some(100),
        };
        let v3 = ui_qp.to_arr_v3_json(101, &[(7, &cf)]);
        assert_eq!(v3["cutoff"], ArrQuality::Bluray720p.radarr_id());
        assert_eq!(v3["formatItems"][0]["format"], 7);
        assert_eq!(v3["formatItems"][0]["score"], 750);

        // Verify single items with `name` do NOT become quality groups in v3 JSON!
        let items = v3["items"].as_array().unwrap();
        let bluray_item = items
            .iter()
            .find(|it| {
                it.pointer("/quality/id").and_then(Value::as_u64)
                    == Some(u64::from(ArrQuality::Bluray720p.radarr_id()))
            })
            .expect("single Bluray-720p item must retain quality object");
        assert!(bluray_item["items"].as_array().unwrap().is_empty());

        let group_item = items
            .iter()
            .find(|it| it["name"].as_str() == Some("WEB 1080p"))
            .expect("WEB 1080p group must be preserved");
        assert_eq!(group_item["items"].as_array().unwrap().len(), 2);

        let reparsed = ArrQualityProfile::from_canonical_or_legacy_json(
            &v3,
            "ui-1",
            "UI 720p First",
            MediaKind::Movie,
        )
        .unwrap();
        assert_eq!(reparsed.cutoff_id, ui_qp.cutoff_id);
        assert_eq!(reparsed.min_upgrade_format_score, 25);
    }

    #[test]
    fn from_trash_profile_json_resolves_groups_cutoff_and_score_sets() {
        let cf_json = json!({
            "trash_id": "cf-tid-1",
            "name": "TrueHD ATMOS",
            "trash_scores": { "default": 500, "sqp": 2500 },
            "specifications": [{
                "name": "TrueHD",
                "implementation": "ReleaseTitleSpecification",
                "fields": { "value": "truehd" }
            }]
        });
        let ccf = CustomFormat::from_canonical_or_arr_json(&cf_json, MediaKind::Movie).unwrap();
        let mut cf_map = HashMap::new();
        cf_map.insert("cf-tid-1".to_string(), &ccf);

        let trash_profile = json!({
            "trash_id": "prof-tid-1",
            "name": "SQP-1 (1080p)",
            "upgradeAllowed": true,
            "cutoff": "WEB 1080p",
            "minFormatScore": 0,
            "cutoffFormatScore": 10000,
            "minUpgradeFormatScore": 1,
            "trash_score_set": "sqp",
            "language": "English",
            "items": [
                { "name": "Remux-1080p", "allowed": true },
                { "name": "WEB 1080p", "allowed": true, "items": ["WEBDL-1080p", "WEBRip-1080p"] },
                { "name": "HDTV-1080p", "allowed": false }
            ],
            "formatItems": {
                "TrueHD ATMOS": "cf-tid-1"
            }
        });
        let qp = ArrQualityProfile::from_trash_profile_json(
            &trash_profile,
            MediaKind::Movie,
            &cf_map,
            None,
        )
        .unwrap();
        assert_eq!(qp.calculate_custom_format_score(&[&ccf.format]), 2500);
        assert_eq!(qp.get_cutoff_index().index, 1);
    }

    #[test]
    fn effective_disk_cutoff_strips_pack_only_bonus_when_included_in_cutoff() {
        let mut qp = ArrQualityProfile::preset("HD-1080p", MediaKind::Tv);
        let sp = CustomFormat {
            id: "sonarr:39".into(),
            name: "Season Pack".into(),
            include_when_renaming: false,
            default_score: None,
            specifications: vec![CustomFormatSpecification {
                name: "Season Pack".into(),
                negate: false,
                required: true,
                spec: CustomFormatSpecKind::ReleaseType {
                    release_type: crate::parser::ReleaseType::SeasonPack,
                },
            }],
        };

        assert_eq!(
            qp.effective_disk_cutoff_format_score(&[]),
            qp.cutoff_format_score
        );

        qp.format_scores.insert("Season Pack".into(), 5000);
        qp.cutoff_format_score = 5000;
        assert_eq!(
            qp.effective_disk_cutoff_format_score(std::slice::from_ref(&sp)),
            0
        );

        qp.cutoff_format_score = 6700;
        assert_eq!(
            qp.effective_disk_cutoff_format_score(std::slice::from_ref(&sp)),
            1700
        );

        qp.cutoff_format_score = 1700;
        assert_eq!(
            qp.effective_disk_cutoff_format_score(std::slice::from_ref(&sp)),
            1700
        );

        qp.format_scores.insert("Season Pack".into(), -10_000);
        qp.cutoff_format_score = 1700;
        assert_eq!(qp.effective_disk_cutoff_format_score(&[sp]), 1700);
    }

    #[test]
    fn as01_as33_as34_as39_profile_ordering_regex_nzb_and_pack_cutoff() {
        let cf_map = HashMap::new();
        let prof_same_res = json!({
            "name": "SameRes + DVD",
            "upgradeAllowed": true,
            "cutoff": "Remux-1080p",
            "items": [
                { "name": "Remux-1080p", "allowed": true },
                { "name": "Bluray-1080p", "allowed": true },
                { "name": "WEBDL-1080p", "allowed": true },
                { "name": "HDTV-1080p", "allowed": false },
                { "name": "DVD", "allowed": false }
            ]
        });
        let qp = ArrQualityProfile::from_trash_profile_json(
            &prof_same_res,
            MediaKind::Movie,
            &cf_map,
            None,
        )
        .unwrap();
        assert!(
            qp.get_index(ArrQuality::Remux1080p, false).index
                > qp.get_index(ArrQuality::Hdtv1080p, false).index
        );
        assert!(
            qp.get_index(ArrQuality::Remux1080p, false).index
                > qp.get_index(ArrQuality::Dvd, false).index
        );

        // AS-33: lookaround in ReleaseProfile::term_matches
        assert!(ReleaseProfile::term_matches(
            "/(?!1080p)x265/i",
            "Show.S01E01.720p.x265-GRP"
        ));

        // AS-34: nzb treated identically to usenet in DelayProfile
        let dp = DelayProfile {
            enable_usenet: true,
            enable_torrent: false,
            usenet_delay_mins: 15,
            torrent_delay_mins: 60,
            ..Default::default()
        };
        assert!(dp.protocol_allowed("nzb"));
        assert_eq!(dp.delay_minutes("nzb"), 15);
        let dp_tor = DelayProfile {
            enable_usenet: false,
            enable_torrent: true,
            ..Default::default()
        };
        assert!(!dp_tor.protocol_allowed("nzb"));

        // AS-39: mutually exclusive pack-only CFs take max instead of sum
        let mut p = ArrQualityProfile::preset("HD-1080p", MediaKind::Tv);
        let sp = CustomFormat {
            id: "sp".into(),
            name: "Season Pack".into(),
            include_when_renaming: false,
            default_score: None,
            specifications: vec![CustomFormatSpecification {
                name: "SP".into(),
                negate: false,
                required: true,
                spec: CustomFormatSpecKind::ReleaseType {
                    release_type: crate::parser::ReleaseType::SeasonPack,
                },
            }],
        };
        let msp = CustomFormat {
            id: "msp".into(),
            name: "Multi-Season Pack".into(),
            include_when_renaming: false,
            default_score: None,
            specifications: vec![CustomFormatSpecification {
                name: "MSP".into(),
                negate: false,
                required: true,
                spec: CustomFormatSpecKind::ReleaseType {
                    release_type: crate::parser::ReleaseType::MultiSeasonPack,
                },
            }],
        };
        p.format_scores.insert("Season Pack".into(), 5000);
        p.format_scores.insert("Multi-Season Pack".into(), 5000);
        p.cutoff_format_score = 10_000;
        assert_eq!(p.effective_disk_cutoff_format_score(&[sp, msp]), 5000);
    }
}
