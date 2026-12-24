use crate::definitions::{AnnounceMetadata, IrcAnnounce};
use chrono::{DateTime, Duration as ChronoDuration, Utc};
use monarr_core::config::RacerFilterConfig;
use monarr_core::{MonarrError, Result};
use monarr_kernel::memory::LruCache;
use regex::{Regex, RegexBuilder};
use serde::{Deserialize, Serialize};
use std::collections::{HashMap, VecDeque};

pub const MAX_COMPILED_FILTERS: usize = 256;
pub const FILTER_REGEX_SIZE_LIMIT: usize = 128 * 1024;
const MAX_RATE_TIMESTAMPS_PER_FILTER: usize = 512;
const DUPLICATE_CACHE_CAP: usize = 512;

fn default_true() -> bool {
    true
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct AutobrrFilterConfig {
    pub id: Option<String>,
    pub name: String,
    #[serde(default = "default_true")]
    pub enabled: bool,
    pub priority: i32,
    pub tracker: Option<String>,
    pub trackers: Vec<String>,
    pub title_regex: Option<String>,
    pub exclude_regex: Option<String>,
    pub match_releases: Vec<String>,
    pub except_releases: Vec<String>,
    pub shows: Vec<String>,
    pub seasons: Option<String>,
    pub episodes: Option<String>,
    pub years: Option<String>,
    pub resolutions: Vec<String>,
    pub sources: Vec<String>,
    pub codecs: Vec<String>,
    pub containers: Vec<String>,
    pub origins: Vec<String>,
    pub release_types: Vec<String>,
    pub freeleech_only: bool,
    pub freeleech_percent: Option<u8>,
    pub min_size_mb: Option<u64>,
    pub max_size_mb: Option<u64>,
    pub min_size_bytes: Option<u64>,
    pub max_size_bytes: Option<u64>,
    pub uploaders: Vec<String>,
    pub except_uploaders: Vec<String>,
    pub categories: Vec<String>,
    pub tags: Vec<String>,
    pub except_tags: Vec<String>,
    pub match_release_groups: Vec<String>,
    pub except_release_groups: Vec<String>,
    pub exclude_foreign: bool,
    pub require_dual_audio: bool,
    pub fasttorrent_only: bool,
    pub delay_secs: u64,
    pub category: Option<String>,
    pub target_catalog: Option<String>,
    pub max_grabs_per_hour: Option<u32>,
    pub max_downloads_per_hour: Option<u32>,
    pub max_downloads_per_day: Option<u32>,
    pub max_downloads_per_week: Option<u32>,
    pub dedup_window_hours: Option<u32>,
    /// Explicitly blocked by Monarr security policy; if non-empty, compilation rejects the filter.
    pub external_script: Option<String>,
}

impl AutobrrFilterConfig {
    /// Read a filter from an API request: the bare filter, or `{id, name, enabled, priority, filter}`.
    /// A dropped field would save a filter that matches more than the one sent, so refuse it.
    pub fn from_request(req: &serde_json::Value) -> Result<Self> {
        let invalid = |m: String| MonarrError::Parse(format!("invalid racer filter: {m}"));
        let mut fields = req
            .as_object()
            .cloned()
            .ok_or_else(|| invalid("expected an object".into()))?;
        match fields.remove("filter") {
            None => {}
            Some(serde_json::Value::Object(mut filter)) => {
                fields.retain(|_, v| !v.is_null());
                filter.append(&mut fields);
                fields = filter;
            }
            Some(_) => return Err(invalid("'filter' must be an object".into())),
        }
        let known = serde_json::to_value(Self::default()).map_err(|e| invalid(e.to_string()))?;
        let unknown: Vec<&str> = fields
            .keys()
            .filter(|k| known.get(k.as_str()).is_none())
            .map(String::as_str)
            .collect();
        if !unknown.is_empty() {
            return Err(invalid(format!("unknown field(s) {}", unknown.join(", "))));
        }
        let mut cfg: Self = serde_json::from_value(serde_json::Value::Object(fields))
            .map_err(|e| invalid(e.to_string()))?;
        cfg.name = cfg.name.trim().to_string();
        if cfg.name.is_empty() {
            return Err(invalid("missing 'name'".into()));
        }
        cfg.id = cfg
            .id
            .map(|id| id.trim().to_string())
            .filter(|id| !id.is_empty());
        CompiledFilter::compile(cfg.clone())?;
        Ok(cfg)
    }
}

impl From<&RacerFilterConfig> for AutobrrFilterConfig {
    fn from(f: &RacerFilterConfig) -> Self {
        Self {
            id: Some(f.name.clone()),
            name: f.name.clone(),
            enabled: f.enabled,
            priority: 0,
            tracker: f.tracker.clone(),
            title_regex: f.title_regex.clone(),
            exclude_regex: f.exclude_regex.clone(),
            min_size_mb: f.min_size_mb,
            max_size_mb: f.max_size_mb,
            freeleech_only: f.freeleech_only,
            delay_secs: f.delay_secs,
            category: f.category.clone(),
            max_grabs_per_hour: f.max_grabs_per_hour,
            except_uploaders: f.except_uploaders.clone(),
            exclude_foreign: f.exclude_foreign,
            require_dual_audio: f.require_dual_audio,
            fasttorrent_only: f.fasttorrent_only,
            categories: f.categories.clone(),
            ..Default::default()
        }
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilterMatch {
    pub filter_name: String,
    pub delay_secs: u64,
    pub category: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CompiledFilterMatch {
    pub filter_id: String,
    pub filter_name: String,
    pub delay_secs: u64,
    pub category: Option<String>,
    pub target_catalog: Option<String>,
    pub dedup_window_hours: Option<u32>,
}

impl From<CompiledFilterMatch> for FilterMatch {
    fn from(m: CompiledFilterMatch) -> Self {
        Self {
            filter_name: m.filter_name,
            delay_secs: m.delay_secs,
            category: m.category,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FilterRejection {
    pub filter_id: String,
    pub filter_name: String,
    pub reason: String,
}

#[derive(Debug, Clone)]
enum RangeRule {
    Exact(u32),
    Range(u32, u32),
    Min(u32),
}

impl RangeRule {
    fn matches(&self, val: u32) -> bool {
        match self {
            Self::Exact(v) => val == *v,
            Self::Range(lo, hi) => val >= *lo && val <= *hi,
            Self::Min(lo) => val >= *lo,
        }
    }
}

fn parse_range_expr(raw: &str) -> Result<Vec<RangeRule>> {
    let mut rules = Vec::new();
    for part in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
        if let Some(prefix) = part.strip_suffix('+') {
            let n = prefix
                .trim()
                .parse::<u32>()
                .map_err(|_| MonarrError::Parse(format!("invalid range expression '{part}'")))?;
            rules.push(RangeRule::Min(n));
        } else if let Some((lo_s, hi_s)) = part.split_once('-') {
            let lo = lo_s
                .trim()
                .parse::<u32>()
                .map_err(|_| MonarrError::Parse(format!("invalid range start in '{part}'")))?;
            let hi = hi_s
                .trim()
                .parse::<u32>()
                .map_err(|_| MonarrError::Parse(format!("invalid range end in '{part}'")))?;
            rules.push(RangeRule::Range(lo.min(hi), lo.max(hi)));
        } else {
            let n = part
                .parse::<u32>()
                .map_err(|_| MonarrError::Parse(format!("invalid numeric value '{part}'")))?;
            rules.push(RangeRule::Exact(n));
        }
    }
    Ok(rules)
}

fn compile_filter_regex(pattern: &str) -> Result<Regex> {
    RegexBuilder::new(pattern)
        .size_limit(FILTER_REGEX_SIZE_LIMIT)
        .dfa_size_limit(FILTER_REGEX_SIZE_LIMIT)
        .build()
        .map_err(|e| {
            MonarrError::Parse(format!(
                "invalid or oversized filter regex '{pattern}': {e}"
            ))
        })
}

/// Convert an Autobrr pattern item (either `/regex/` or glob with `*`/`?`) into a bounded case-insensitive Regex.
fn compile_autobrr_pattern(raw: &str) -> Result<Regex> {
    let trimmed = raw.trim();
    if trimmed.len() >= 2 && trimmed.starts_with('/') && trimmed.ends_with('/') {
        let inner = &trimmed[1..trimmed.len() - 1];
        return compile_filter_regex(&format!("(?i){inner}"));
    }
    // Glob translation: * -> .*, ? -> ., anchored to whole string if glob wildcards exist,
    // or case-insensitive substring/glob match consistent with Autobrr.
    let mut pat = String::with_capacity(trimmed.len() * 2 + 8);
    pat.push_str("(?i)");
    let has_wild = trimmed.contains('*') || trimmed.contains('?');
    if has_wild {
        pat.push('^');
    }
    for ch in trimmed.chars() {
        match ch {
            '*' => pat.push_str(".*"),
            '?' => pat.push('.'),
            other => pat.push_str(&regex::escape(&other.to_string())),
        }
    }
    if has_wild {
        pat.push('$');
    }
    compile_filter_regex(&pat)
}

fn compile_pattern_list(items: &[String]) -> Result<Vec<Regex>> {
    let mut out = Vec::new();
    for item in items {
        for sub in item.split(',').map(str::trim).filter(|s| !s.is_empty()) {
            out.push(compile_autobrr_pattern(sub)?);
        }
    }
    Ok(out)
}

#[derive(Debug, Clone)]
pub struct CompiledFilter {
    pub id: String,
    pub cfg: AutobrrFilterConfig,
    title_re: Option<Regex>,
    exclude_re: Option<Regex>,
    match_release_res: Vec<Regex>,
    except_release_res: Vec<Regex>,
    show_res: Vec<Regex>,
    season_rules: Vec<RangeRule>,
    episode_rules: Vec<RangeRule>,
    year_rules: Vec<RangeRule>,
}

impl CompiledFilter {
    pub fn compile(cfg: AutobrrFilterConfig) -> Result<Self> {
        if let Some(ref script) = cfg.external_script {
            if !script.trim().is_empty() {
                return Err(MonarrError::Policy(
                    "external_script execution in filters is disabled by Monarr security policy"
                        .into(),
                ));
            }
        }
        let id = cfg
            .id
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .unwrap_or(cfg.name.as_str())
            .to_string();
        let title_re = cfg
            .title_regex
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(compile_filter_regex)
            .transpose()?;
        let exclude_re = cfg
            .exclude_regex
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(compile_filter_regex)
            .transpose()?;
        let match_release_res = compile_pattern_list(&cfg.match_releases)?;
        let except_release_res = compile_pattern_list(&cfg.except_releases)?;
        let show_res = compile_pattern_list(&cfg.shows)?;
        let season_rules = cfg
            .seasons
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(parse_range_expr)
            .transpose()?
            .unwrap_or_default();
        let episode_rules = cfg
            .episodes
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(parse_range_expr)
            .transpose()?
            .unwrap_or_default();
        let year_rules = cfg
            .years
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(parse_range_expr)
            .transpose()?
            .unwrap_or_default();

        Ok(Self {
            id,
            cfg,
            title_re,
            exclude_re,
            match_release_res,
            except_release_res,
            show_res,
            season_rules,
            episode_rules,
            year_rules,
        })
    }

    pub fn effective_hourly_limit(&self) -> Option<u32> {
        self.cfg
            .max_downloads_per_hour
            .or(self.cfg.max_grabs_per_hour)
    }

    pub fn matches(&self, announce: &IrcAnnounce) -> std::result::Result<(), &'static str> {
        if !self.cfg.enabled {
            return Err("disabled");
        }
        // Tracker check (supports single `tracker` or `trackers` list)
        let mut tracker_filters: Vec<&str> = Vec::new();
        if let Some(ref tr) = self.cfg.tracker {
            let t = tr.trim();
            if !t.is_empty() {
                tracker_filters.push(t);
            }
        }
        for t in &self.cfg.trackers {
            let trimmed = t.trim();
            if !trimmed.is_empty() {
                tracker_filters.push(trimmed);
            }
        }
        if !tracker_filters.is_empty() {
            let ann_key = crate::irc_resolve::normalize_tracker_key(&announce.tracker);
            if !tracker_filters
                .iter()
                .any(|t| crate::irc_resolve::normalize_tracker_key(t) == ann_key)
            {
                return Err("tracker_mismatch");
            }
        }

        // Freeleech & percent
        if self.cfg.freeleech_only && !announce.is_freeleech {
            return Err("freeleech_required");
        }
        if let Some(min_pct) = self.cfg.freeleech_percent {
            let pct = announce
                .metadata
                .as_ref()
                .and_then(|m| m.freeleech_percent)
                .unwrap_or(if announce.is_freeleech { 100 } else { 0 });
            if pct < min_pct {
                return Err("freeleech_percent_too_low");
            }
        }

        // Size checks (bytes take precedence if specified, else MB)
        let min_bytes = self
            .cfg
            .min_size_bytes
            .or_else(|| self.cfg.min_size_mb.map(|m| m.saturating_mul(1024 * 1024)));
        if let Some(min_b) = min_bytes {
            if announce.size_bytes < min_b {
                return Err("size_too_small");
            }
        }
        let max_bytes = self
            .cfg
            .max_size_bytes
            .or_else(|| self.cfg.max_size_mb.map(|m| m.saturating_mul(1024 * 1024)));
        if let Some(max_b) = max_bytes {
            if announce.size_bytes > max_b {
                return Err("size_too_large");
            }
        }

        // Regex title / exclude
        if let Some(ref re) = self.title_re {
            if !re.is_match(&announce.title) {
                return Err("title_regex_mismatch");
            }
        }
        if let Some(ref re) = self.exclude_re {
            if re.is_match(&announce.title) {
                return Err("exclude_regex_matched");
            }
        }

        // Autobrr match_releases / except_releases
        if !self.match_release_res.is_empty()
            && !self
                .match_release_res
                .iter()
                .any(|re| re.is_match(&announce.title))
        {
            return Err("match_releases_mismatch");
        }
        if self
            .except_release_res
            .iter()
            .any(|re| re.is_match(&announce.title))
        {
            return Err("except_releases_matched");
        }

        // Shows match (checks metadata.series or title)
        if !self.show_res.is_empty() {
            let series = announce
                .metadata
                .as_ref()
                .and_then(|m| m.series.as_deref())
                .unwrap_or("");
            let matched = self.show_res.iter().any(|re| {
                (!series.is_empty() && re.is_match(series)) || re.is_match(&announce.title)
            });
            if !matched {
                return Err("shows_mismatch");
            }
        }

        let meta = announce.metadata.as_ref();

        // Seasons / Episodes / Years
        if !self.season_rules.is_empty() {
            let Some(season) = meta.and_then(|m| m.season) else {
                return Err("season_mismatch");
            };
            if !self.season_rules.iter().any(|r| r.matches(season)) {
                return Err("season_mismatch");
            }
        }
        if !self.episode_rules.is_empty() {
            let Some(ep) = meta.and_then(|m| m.episode) else {
                return Err("episode_mismatch");
            };
            if !self.episode_rules.iter().any(|r| r.matches(ep)) {
                return Err("episode_mismatch");
            }
        }
        if !self.year_rules.is_empty() {
            let Some(year) = meta.and_then(|m| m.year) else {
                return Err("year_mismatch");
            };
            if !self.year_rules.iter().any(|r| r.matches(u32::from(year))) {
                return Err("year_mismatch");
            }
        }

        // Quality / media attributes
        check_list_attr(
            &self.cfg.resolutions,
            meta.and_then(|m| m.resolution.as_deref()),
            &announce.title,
            "resolution_mismatch",
        )?;
        check_list_attr(
            &self.cfg.sources,
            meta.and_then(|m| m.source.as_deref()),
            &announce.title,
            "source_mismatch",
        )?;
        check_list_attr(
            &self.cfg.codecs,
            meta.and_then(|m| m.codec.as_deref()),
            &announce.title,
            "codec_mismatch",
        )?;
        check_list_attr(
            &self.cfg.containers,
            meta.and_then(|m| m.container.as_deref()),
            &announce.title,
            "container_mismatch",
        )?;

        if !self.cfg.origins.is_empty() {
            let Some(origin) = meta.and_then(|m| m.origin.as_deref()) else {
                return Err("origin_mismatch");
            };
            if !list_contains_ci(&self.cfg.origins, origin) {
                return Err("origin_mismatch");
            }
        }
        if !self.cfg.release_types.is_empty() {
            let rtype = meta.and_then(|m| m.release_type.as_deref().or(m.category.as_deref()));
            let Some(rt) = rtype else {
                return Err("release_type_mismatch");
            };
            if !list_contains_ci(&self.cfg.release_types, rt) {
                return Err("release_type_mismatch");
            }
        }

        // Uploaders allow/except
        if !self.cfg.uploaders.is_empty() {
            let Some(up) = meta.and_then(|m| m.uploader.as_deref()) else {
                return Err("uploader_not_allowed");
            };
            if !list_contains_ci(&self.cfg.uploaders, up) {
                return Err("uploader_not_allowed");
            }
        }
        if let Some(up) = meta.and_then(|m| m.uploader.as_deref()) {
            if list_contains_ci(&self.cfg.except_uploaders, up) {
                return Err("uploader_excluded");
            }
        }

        // Release groups match / except
        if !self.cfg.match_release_groups.is_empty() {
            let Some(rg) = meta.and_then(|m| m.release_group.as_deref()) else {
                return Err("release_group_mismatch");
            };
            if !list_contains_ci(&self.cfg.match_release_groups, rg) {
                return Err("release_group_mismatch");
            }
        }
        if let Some(rg) = meta.and_then(|m| m.release_group.as_deref()) {
            if list_contains_ci(&self.cfg.except_release_groups, rg) {
                return Err("release_group_excluded");
            }
        }

        // Tags match / except
        let tags: &[String] = meta.map(|m| m.tags.as_slice()).unwrap_or(&[]);
        if !self.cfg.tags.is_empty()
            && !self.cfg.tags.iter().any(|req| {
                tags.iter()
                    .any(|t| t.trim().eq_ignore_ascii_case(req.trim()))
            })
        {
            return Err("tags_mismatch");
        }
        if !self.cfg.except_tags.is_empty()
            && self.cfg.except_tags.iter().any(|exc| {
                tags.iter()
                    .any(|t| t.trim().eq_ignore_ascii_case(exc.trim()))
            })
        {
            return Err("tags_excluded");
        }

        // Extended BTN / tracker metadata flags
        if let Some(m) = meta {
            if self.cfg.exclude_foreign && m.foreign {
                return Err("foreign_excluded");
            }
            if self.cfg.require_dual_audio && !m.dual_audio {
                return Err("dual_audio_required");
            }
            if self.cfg.fasttorrent_only && !m.fasttorrent {
                return Err("fasttorrent_required");
            }
            if !self.cfg.categories.is_empty() {
                let Some(ref cat) = m.category else {
                    return Err("category_mismatch");
                };
                if !list_contains_ci(&self.cfg.categories, cat) {
                    return Err("category_mismatch");
                }
            }
        } else if self.cfg.require_dual_audio
            || self.cfg.fasttorrent_only
            || !self.cfg.categories.is_empty()
        {
            return Err("missing_metadata");
        }

        Ok(())
    }

    pub fn to_match(&self) -> CompiledFilterMatch {
        CompiledFilterMatch {
            filter_id: self.id.clone(),
            filter_name: self.cfg.name.clone(),
            delay_secs: self.cfg.delay_secs,
            category: self.cfg.category.clone(),
            target_catalog: self.cfg.target_catalog.clone(),
            dedup_window_hours: self.cfg.dedup_window_hours,
        }
    }
}

fn list_contains_ci(haystack: &[String], needle: &str) -> bool {
    let n = needle.trim();
    haystack
        .iter()
        .any(|item| item.trim().eq_ignore_ascii_case(n))
}

fn check_list_attr(
    wanted: &[String],
    meta_val: Option<&str>,
    title: &str,
    err_code: &'static str,
) -> std::result::Result<(), &'static str> {
    if wanted.is_empty() {
        return Ok(());
    }
    if let Some(v) = meta_val {
        if list_contains_ci(wanted, v) {
            return Ok(());
        }
    }
    let low_title = title.to_ascii_lowercase();
    if wanted.iter().any(|w| {
        let token = w.trim().to_ascii_lowercase();
        !token.is_empty() && crate::definitions::contains_delimited_token(&low_title, &token)
    }) {
        return Ok(());
    }
    Err(err_code)
}

pub fn compile_filters(configs: &[AutobrrFilterConfig]) -> Result<Vec<CompiledFilter>> {
    if configs.len() > MAX_COMPILED_FILTERS {
        return Err(MonarrError::Policy(format!(
            "filter count {} exceeds max cap ({MAX_COMPILED_FILTERS})",
            configs.len()
        )));
    }
    let mut compiled = Vec::with_capacity(configs.len());
    for cfg in configs {
        compiled.push(CompiledFilter::compile(cfg.clone())?);
    }
    compiled.sort_by(|a, b| {
        a.cfg
            .priority
            .cmp(&b.cfg.priority)
            .then_with(|| a.cfg.name.cmp(&b.cfg.name))
    });
    Ok(compiled)
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct FilterTestResult {
    pub matched: Option<CompiledFilterMatch>,
    pub rejections: Vec<FilterRejection>,
}

pub fn evaluate_compiled_filters(
    announce: &IrcAnnounce,
    filters: &[CompiledFilter],
) -> FilterTestResult {
    let mut rejections = Vec::new();
    for f in filters {
        match f.matches(announce) {
            Ok(()) => {
                return FilterTestResult {
                    matched: Some(f.to_match()),
                    rejections,
                };
            }
            Err(reason) => {
                rejections.push(FilterRejection {
                    filter_id: f.id.clone(),
                    filter_name: f.cfg.name.clone(),
                    reason: reason.to_string(),
                });
            }
        }
    }
    FilterTestResult {
        matched: None,
        rejections,
    }
}

/// Sliding-window rate limiter supporting hourly, daily, and weekly caps per filter.
#[derive(Debug, Default)]
pub struct FilterRateLimiter {
    windows: HashMap<String, VecDeque<DateTime<Utc>>>,
}

impl FilterRateLimiter {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn check_and_record(
        &mut self,
        filter_id: &str,
        hourly: Option<u32>,
        daily: Option<u32>,
        weekly: Option<u32>,
    ) -> std::result::Result<(), &'static str> {
        let now = Utc::now();
        let week_cutoff = now - ChronoDuration::days(7);
        let day_cutoff = now - ChronoDuration::days(1);
        let hour_cutoff = now - ChronoDuration::hours(1);

        let q = self.windows.entry(filter_id.to_string()).or_default();
        while q.front().is_some_and(|t| *t < week_cutoff) {
            q.pop_front();
        }
        if let Some(h_cap) = hourly {
            let count = q.iter().filter(|t| **t >= hour_cutoff).count();
            if count >= h_cap as usize {
                return Err("rate_limit_hourly");
            }
        }
        if let Some(d_cap) = daily {
            let count = q.iter().filter(|t| **t >= day_cutoff).count();
            if count >= d_cap as usize {
                return Err("rate_limit_daily");
            }
        }
        if let Some(w_cap) = weekly {
            if q.len() >= w_cap as usize {
                return Err("rate_limit_weekly");
            }
        }

        if q.len() >= MAX_RATE_TIMESTAMPS_PER_FILTER {
            q.pop_front();
        }
        q.push_back(now);
        Ok(())
    }

    pub(crate) fn check_and_record_at(
        &mut self,
        filter_id: &str,
        hourly: Option<u32>,
        daily: Option<u32>,
        weekly: Option<u32>,
        now: DateTime<Utc>,
    ) -> std::result::Result<(), &'static str> {
        let week_cutoff = now - ChronoDuration::days(7);
        let day_cutoff = now - ChronoDuration::days(1);
        let hour_cutoff = now - ChronoDuration::hours(1);

        let q = self.windows.entry(filter_id.to_string()).or_default();
        while q.front().is_some_and(|t| *t < week_cutoff) {
            q.pop_front();
        }
        if let Some(h_cap) = hourly {
            let count = q.iter().filter(|t| **t >= hour_cutoff).count();
            if count >= h_cap as usize {
                return Err("rate_limit_hourly");
            }
        }
        if let Some(d_cap) = daily {
            let count = q.iter().filter(|t| **t >= day_cutoff).count();
            if count >= d_cap as usize {
                return Err("rate_limit_daily");
            }
        }
        if let Some(w_cap) = weekly {
            if q.len() >= w_cap as usize {
                return Err("rate_limit_weekly");
            }
        }

        if q.len() >= MAX_RATE_TIMESTAMPS_PER_FILTER {
            q.pop_front();
        }
        q.push_back(now);
        Ok(())
    }

    pub(crate) fn remove_at(&mut self, filter_id: &str, at: DateTime<Utc>) {
        if let Some(q) = self.windows.get_mut(filter_id) {
            if let Some(pos) = q.iter().rposition(|t| *t == at) {
                q.remove(pos);
            }
        }
    }

    pub(crate) fn record_at(&mut self, filter_id: &str, at: DateTime<Utc>) {
        let now = Utc::now();
        let week_cutoff = now - ChronoDuration::days(7);
        if at < week_cutoff {
            return;
        }
        let q = self.windows.entry(filter_id.to_string()).or_default();
        while q.front().is_some_and(|t| *t < week_cutoff) {
            q.pop_front();
        }
        let pos = q.partition_point(|t| *t <= at);
        q.insert(pos, at);
        while q.len() > MAX_RATE_TIMESTAMPS_PER_FILTER {
            q.pop_front();
        }
    }
}

/// Bounded in-memory duplicate release detector keyed by `tracker_key:title` / `tracker_key:info_hash`.
#[derive(Debug)]
pub struct DuplicateAnnounceCache {
    seen: LruCache<String, DateTime<Utc>>,
}

impl Default for DuplicateAnnounceCache {
    fn default() -> Self {
        Self::new()
    }
}

impl DuplicateAnnounceCache {
    pub fn new() -> Self {
        Self {
            seen: LruCache::new(DUPLICATE_CACHE_CAP),
        }
    }

    pub fn capacity(&self) -> usize {
        self.seen.capacity()
    }

    pub fn check_and_record(
        &mut self,
        tracker_key: &str,
        title: &str,
        info_hash: Option<&str>,
        window_hours: u32,
    ) -> bool {
        let Some(keys) = self.unseen(tracker_key, title, info_hash, window_hours) else {
            return true;
        };
        self.record(keys);
        false
    }

    /// Callers hold the same cache lock from lookup through admission. A
    /// rejected release must not extend a window or displace an accepted key.
    pub(crate) fn unseen(
        &self,
        tracker_key: &str,
        title: &str,
        info_hash: Option<&str>,
        window_hours: u32,
    ) -> Option<AnnounceKeys> {
        let cutoff = dedup_cutoff(Utc::now(), window_hours);
        let keys = AnnounceKeys::new(tracker_key, title, info_hash);
        let seen = |key: &String| self.seen.peek(key).is_some_and(|ts| *ts >= cutoff);
        if seen(&keys.title) || keys.hash.as_ref().is_some_and(seen) {
            return None;
        }
        Some(keys)
    }

    pub(crate) fn record(&mut self, keys: AnnounceKeys) {
        self.record_at(keys, Utc::now());
    }

    pub(crate) fn record_at(&mut self, keys: AnnounceKeys, recorded_at: DateTime<Utc>) {
        if let Some(hash) = keys.hash {
            self.insert_if_newer(hash, recorded_at);
        }
        self.insert_if_newer(keys.title, recorded_at);
    }

    pub(crate) fn remove_if_at(&mut self, keys: &AnnounceKeys, recorded_at: DateTime<Utc>) {
        if let Some(ref hash) = keys.hash {
            if self.seen.peek(hash).is_some_and(|ts| *ts == recorded_at) {
                self.seen.remove(hash);
            }
        }
        if self
            .seen
            .peek(&keys.title)
            .is_some_and(|ts| *ts == recorded_at)
        {
            self.seen.remove(&keys.title);
        }
    }

    fn insert_if_newer(&mut self, key: String, recorded_at: DateTime<Utc>) {
        if self
            .seen
            .peek(&key)
            .is_none_or(|existing| recorded_at > *existing)
        {
            self.seen.insert(key, recorded_at);
        }
    }
}

pub(crate) fn dedup_cutoff(now: DateTime<Utc>, window_hours: u32) -> DateTime<Utc> {
    now.checked_sub_signed(ChronoDuration::hours(i64::from(window_hours.max(1))))
        .unwrap_or(DateTime::<Utc>::MIN_UTC)
}

#[derive(Debug, Clone)]
pub(crate) struct AnnounceKeys {
    title: String,
    hash: Option<String>,
}

impl AnnounceKeys {
    pub(crate) fn new(tracker_key: &str, title: &str, info_hash: Option<&str>) -> Self {
        let tracker = tracker_key.trim().to_ascii_lowercase();
        let title = format!("t:{tracker}:{}", title.trim().to_ascii_lowercase());
        let hash = info_hash
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(|h| format!("h:{tracker}:{}", h.to_ascii_lowercase()));
        Self { title, hash }
    }
}

/// Legacy compatibility helper: evaluates `RacerFilterConfig` slice.
pub fn evaluate_filters(
    announce: &IrcAnnounce,
    filters: &[RacerFilterConfig],
) -> Option<FilterMatch> {
    let configs: Vec<AutobrrFilterConfig> = filters.iter().map(AutobrrFilterConfig::from).collect();
    let compiled = compile_filters(&configs).ok()?;
    evaluate_compiled_filters(announce, &compiled)
        .matched
        .map(FilterMatch::from)
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct BtnExtendedFilter {
    pub except_uploaders: Vec<String>,
    pub exclude_foreign: bool,
    pub require_dual_audio: bool,
    pub fasttorrent_only: bool,
    pub categories: Vec<String>,
}

pub fn matches_btn_extended_filter(announce: &IrcAnnounce, filter: &BtnExtendedFilter) -> bool {
    let Some(ref meta): Option<AnnounceMetadata> = announce.metadata else {
        return !filter.require_dual_audio
            && !filter.fasttorrent_only
            && filter.categories.is_empty();
    };
    if let Some(ref uploader) = meta.uploader {
        if filter
            .except_uploaders
            .iter()
            .any(|u| u.trim().eq_ignore_ascii_case(uploader.trim()))
        {
            return false;
        }
    }
    if filter.exclude_foreign && meta.foreign {
        return false;
    }
    if filter.require_dual_audio && !meta.dual_audio {
        return false;
    }
    if filter.fasttorrent_only && !meta.fasttorrent {
        return false;
    }
    if !filter.categories.is_empty() {
        let Some(ref cat) = meta.category else {
            return false;
        };
        if !filter
            .categories
            .iter()
            .any(|c| c.trim().eq_ignore_ascii_case(cat.trim()))
        {
            return false;
        }
    }
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn auto020_filter_normalizes_tracker_alias_and_anchors_list_attr_tokens() {
        let filter = CompiledFilter::compile(AutobrrFilterConfig {
            name: "btn-avi".into(),
            enabled: true,
            trackers: vec!["btn".into()],
            containers: vec!["avi".into()],
            ..Default::default()
        })
        .unwrap();

        let gravity_mkv = IrcAnnounce {
            tracker: "landof.tv".into(),
            title: "Gravity.S01E01.1080p.WEB-DL.H.264-GRP".into(),
            download_url: "irc://btn/torrent/1".into(),
            size_bytes: 1_000,
            is_freeleech: true,
            metadata: Some(AnnounceMetadata {
                container: Some("MKV".into()),
                ..Default::default()
            }),
        };
        assert_eq!(filter.matches(&gravity_mkv), Err("container_mismatch"));

        let avi_btn = IrcAnnounce {
            tracker: "broadcasthe.net".into(),
            title: "Show.S01E01.XviD.AVI-GRP".into(),
            download_url: "irc://btn/torrent/2".into(),
            size_bytes: 1_000,
            is_freeleech: true,
            metadata: None,
        };
        assert_eq!(filter.matches(&avi_btn), Ok(()));
    }
}
