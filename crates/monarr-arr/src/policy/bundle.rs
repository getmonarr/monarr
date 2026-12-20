//! Import a single instance from a supplied, versioned policy bundle.
//! Configarr and Dictionarry templates are inert input data. Profilarr / Dictionarry
//! JSON snapshots are resolved Pcd/profile documents, never a database or SQL.
use super::yaml_import::{reject_yaml_aliases, MAX_RECYCLARR_YAML_BYTES};
use chrono::Utc;
use monarr_core::{MediaKind, MonarrError, Result};
use monarr_db::{Database, DelayProfileRow, ReleaseProfileRow};
use monarr_scoring::{
    apply_profile_bundle_extended,
    trash_sync::{BundleExtendedApply, BundleFormat, BundleProfile, UnrepresentableField},
    ArrQuality, ArrQualityProfile, CanonicalCustomFormatRow, CanonicalPolicySnapshot, CustomFormat,
    DelayProfile, Language, MediaKindDefaultWrapper, QualityProfileItem, ReleaseProfile,
};
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::{BTreeMap, HashSet};

fn invalid() -> MonarrError {
    // Parser errors may contain credentials, remote paths or document excerpts.
    MonarrError::Parse("invalid or unsupported policy bundle".into())
}

fn named(s: &str) -> bool {
    !s.is_empty() && s.len() <= 192 && s.trim() == s && !s.chars().any(char::is_control)
}

fn identifier(s: &str) -> bool {
    named(s)
        && !s.contains("..")
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b"-._".contains(&b))
}

fn slugify(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut prev_dash = false;
    for ch in s.chars() {
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
            prev_dash = false;
        } else if !prev_dash && !out.is_empty() {
            out.push('-');
            prev_dash = true;
        }
    }
    while out.ends_with('-') {
        out.pop();
    }
    if out.is_empty() {
        "default".to_string()
    } else {
        out
    }
}

fn normalize_tags(raw: &[String]) -> Result<Vec<String>> {
    let mut out = Vec::new();
    let mut seen = HashSet::new();
    for tag in raw {
        let trimmed = tag.trim();
        if trimmed.is_empty() || trimmed.len() > 192 || trimmed.chars().any(char::is_control) {
            return Err(invalid());
        }
        if seen.insert(trimmed.to_ascii_lowercase()) {
            out.push(trimmed.to_string());
        }
    }
    Ok(out)
}

fn parse_application_kind(application: &str) -> Result<MediaKind> {
    match application {
        "sonarr" | "tv" => Ok(MediaKind::Tv),
        "radarr" | "movie" => Ok(MediaKind::Movie),
        "lidarr" | "music" => Ok(MediaKind::Music),
        "readarr" | "book" => Ok(MediaKind::Book),
        "audiobook" => Ok(MediaKind::Audiobook),
        "comic" => Ok(MediaKind::Comic),
        "manga" => Ok(MediaKind::Manga),
        _ => Err(invalid()),
    }
}

fn canonical_catalog_quality_token(kind: MediaKind, raw: &str) -> Option<(u32, String)> {
    let key = raw.trim().to_ascii_lowercase().replace([' ', '-', '_'], "");
    match kind {
        MediaKind::Music => match key.as_str() {
            "flac" => Some((2001, "FLAC".into())),
            "flac24" | "flac24bit" | "hiresflac" => Some((2002, "FLAC-24".into())),
            "alac" => Some((2003, "ALAC".into())),
            "wav" => Some((2004, "WAV".into())),
            "ape" => Some((2005, "APE".into())),
            "lossless" => Some((2006, "Lossless".into())),
            "webflac" => Some((2007, "WEB-FLAC".into())),
            "cd" | "cdflac" => Some((2008, "CD".into())),
            "vinyl" | "vinylflac" => Some((2009, "Vinyl".into())),
            "mp3320" | "mp3cbr320" => Some((2010, "MP3-320".into())),
            "mp3v0" | "mp3vbr" => Some((2011, "MP3-V0".into())),
            "mp3" => Some((2012, "MP3".into())),
            "aac" | "aac320" => Some((2013, "AAC".into())),
            "opus" => Some((2014, "OPUS".into())),
            "ogg" | "vorbis" => Some((2015, "OGG".into())),
            "web" | "webmp3" => Some((2016, "WEB".into())),
            _ => None,
        },
        MediaKind::Book => match key.as_str() {
            "epub" => Some((2101, "EPUB".into())),
            "kepub" => Some((2102, "KEPUB".into())),
            "azw3" => Some((2103, "AZW3".into())),
            "mobi" => Some((2104, "MOBI".into())),
            "pdf" => Some((2105, "PDF".into())),
            _ => None,
        },
        MediaKind::Audiobook => match key.as_str() {
            "m4b" => Some((2201, "M4B".into())),
            "m4a" => Some((2202, "M4A".into())),
            "flac" => Some((2203, "FLAC".into())),
            "mp3" | "mp3320" | "mp3audiobook" => Some((2204, "MP3".into())),
            "aac" => Some((2205, "AAC".into())),
            "opus" => Some((2206, "OPUS".into())),
            _ => None,
        },
        MediaKind::Comic | MediaKind::Manga => match key.as_str() {
            "cbz" => Some((2301, "CBZ".into())),
            "cbr" => Some((2302, "CBR".into())),
            "cb7" => Some((2303, "CB7".into())),
            "pdf" => Some((2304, "PDF".into())),
            "epub" => Some((2305, "EPUB".into())),
            _ => None,
        },
        _ => None,
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Request {
    source: String,
    application: String,
    instance: String,
    revision: String,
    document: Value,
    #[serde(default)]
    templates: BTreeMap<String, String>,
    plan_id: Option<String>,
    review_id: Option<String>,
    expected_review_id: Option<String>,
    local_preview_revision: Option<String>,
    expected_preview_revision: Option<String>,
    content_digest: Option<String>,
    expected_content_digest: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    target_tags: Vec<String>,
}

fn coalesce_review_token(primary: Option<String>, alias: Option<String>) -> Result<Option<String>> {
    match (primary, alias) {
        (Some(a), Some(b)) if a != b => Err(invalid()),
        (Some(a), _) | (None, Some(a)) => Ok(Some(a)),
        (None, None) => Ok(None),
    }
}

struct NormalizedBundle {
    source: &'static str,
    drafts: Vec<BundleProfile>,
    custom_formats: Vec<CanonicalCustomFormatRow>,
    delay_profiles: Vec<DelayProfileRow>,
    release_profiles: Vec<ReleaseProfileRow>,
    target_tags: Vec<String>,
    unrepresentable_fields: Vec<UnrepresentableField>,
}

pub(super) async fn import(db: &Database, request: Value, dry_run: bool) -> Result<Value> {
    if serde_json::to_vec(&request).map_err(|_| invalid())?.len() > MAX_RECYCLARR_YAML_BYTES {
        return Err(invalid());
    }
    let req: Request = serde_json::from_value(request).map_err(|_| invalid())?;
    if !identifier(&req.instance) || !identifier(&req.revision) {
        return Err(invalid());
    }
    let kind = parse_application_kind(&req.application)?;
    let mut normalized = match req.source.as_str() {
        "configarr" => yaml_bundle(&req, kind, "configarr")?,
        "dictionarry" => dictionarry(&req, kind)?,
        "profilarr" if req.templates.is_empty() => profilarr(req.document, kind, "profilarr")?,
        _ => return Err(invalid()),
    };

    let mut req_tags = Vec::with_capacity(req.tags.len() + req.target_tags.len());
    req_tags.extend(req.tags);
    req_tags.extend(req.target_tags);
    req_tags.extend(normalized.target_tags);
    normalized.target_tags = normalize_tags(&req_tags)?;

    let primary_profile = normalized
        .drafts
        .first()
        .map(|d| d.profile.clone())
        .unwrap_or_else(|| ArrQualityProfile::preset(&req.instance, kind));
    let canonical_cfs: Vec<monarr_scoring::CanonicalCustomFormat> = normalized
        .custom_formats
        .iter()
        .map(|cf| cf.to_canonical_custom_format())
        .collect();
    let canonical_dps: Vec<DelayProfile> = normalized
        .delay_profiles
        .iter()
        .filter_map(|dp| serde_json::from_value(dp.profile_json.clone()).ok())
        .collect();
    let canonical_rps: Vec<ReleaseProfile> = normalized
        .release_profiles
        .iter()
        .filter_map(|rp| serde_json::from_value(rp.profile_json.clone()).ok())
        .collect();

    let mut snap = CanonicalPolicySnapshot {
        source: normalized.source.to_string(),
        source_key: format!(
            "bundle:{}:{}:{}",
            normalized.source,
            kind.as_str(),
            req.instance
        ),
        kind,
        content_digest: String::new(),
        revision: req.revision.clone(),
        local_preview_revision: String::new(),
        quality_profile: primary_profile,
        custom_formats: canonical_cfs,
        delay_profiles: canonical_dps,
        release_profiles: canonical_rps,
        target_tags: normalized.target_tags.clone(),
        score_set: None,
        unrepresentable_fields: normalized.unrepresentable_fields.clone(),
        legacy_bundle: None,
    };
    snap.compute_digests("")?;

    let expected_review_id = coalesce_review_token(req.expected_review_id, req.review_id)?;
    let expected_preview_revision =
        coalesce_review_token(req.expected_preview_revision, req.local_preview_revision)?;
    let expected_content_digest =
        coalesce_review_token(req.expected_content_digest, req.content_digest)?;

    apply_profile_bundle_extended(
        db,
        BundleExtendedApply {
            source: normalized.source,
            instance: req.instance,
            revision: req.revision,
            content_digest: snap.content_digest,
            local_preview_revision: String::new(),
            drafts: normalized.drafts,
            custom_formats: normalized.custom_formats,
            delay_profiles: normalized.delay_profiles,
            release_profiles: normalized.release_profiles,
            target_tags: normalized.target_tags,
            unrepresentable_fields: normalized.unrepresentable_fields,
            expected_plan_id: req.plan_id,
            expected_preview_revision,
            expected_review_id,
            expected_content_digest,
            dry_run,
        },
    )
    .await
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Quality {
    id: Option<u32>,
    name: String,
    enabled: Option<bool>,
    qualities: Vec<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Upgrade {
    allowed: bool,
    until_quality: Option<String>,
    until_score: i32,
    min_format_score: Option<i32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Reset {
    enabled: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Profile {
    name: String,
    qualities: Vec<Quality>,
    #[serde(default)]
    upgrade: Upgrade,
    #[serde(default)]
    min_format_score: i32,
    language: Option<String>,
    reset_unmatched_scores: Option<Reset>,
    quality_sort: Option<String>,
    #[serde(default)]
    tags: Vec<String>,
    score_set: Option<String>,
}

impl Profile {
    fn normalize(
        self,
        kind: MediaKind,
        configarr: bool,
        source: &str,
        unrepresentable: &mut Vec<UnrepresentableField>,
    ) -> Result<(BundleProfile, Vec<String>)> {
        if !named(&self.name)
            || self.qualities.len() > 64
            || !matches!(self.quality_sort.as_deref(), None | Some("top" | "bottom"))
        {
            return Err(invalid());
        }
        let tags = normalize_tags(&self.tags)?;
        if let Some(ref score_set) = self.score_set {
            if !score_set.trim().is_empty() {
                unrepresentable.push(UnrepresentableField {
                    source: source.into(),
                    path: format!("quality_profiles[{}].score_set", self.name),
                    reason: "score_set label is applied only when syncing TRaSH scores dynamically; bundle imports bind explicit scores".into(),
                });
            }
        }
        let is_video = matches!(kind, MediaKind::Tv | MediaKind::Movie);
        let mut seen_quality_ids = HashSet::new();
        let mut names = HashSet::new();
        let mut ids = HashSet::new();
        let mut items = Vec::new();
        let mut cutoff = None;
        let mut group = if configarr { 1000 } else { 1001 };

        for mut entry in self.qualities {
            if !named(&entry.name) || !names.insert(entry.name.to_lowercase()) {
                return Err(invalid());
            }
            let (id, single, members, member_labels) = if entry.qualities.is_empty() {
                if entry.id.is_some() {
                    return Err(invalid());
                }
                if is_video {
                    let q = ArrQuality::from_name(&entry.name);
                    let (qid, canonical) = if kind == MediaKind::Movie {
                        (q.radarr_id(), ArrQuality::from_radarr_id(q.radarr_id()))
                    } else {
                        (q.sonarr_id(), ArrQuality::from_sonarr_id(q.sonarr_id()))
                    };
                    if q == ArrQuality::Unknown || canonical != q || !seen_quality_ids.insert(qid) {
                        return Err(invalid());
                    }
                    (qid, Some(q), Vec::new(), None)
                } else {
                    let (qid, canon_name) =
                        canonical_catalog_quality_token(kind, &entry.name).ok_or_else(invalid)?;
                    if !seen_quality_ids.insert(qid) {
                        return Err(invalid());
                    }
                    (qid, None, Vec::new(), Some(canon_name))
                }
            } else {
                if configarr {
                    entry.qualities.reverse();
                }
                let members = if is_video {
                    entry
                        .qualities
                        .iter()
                        .map(|n| {
                            let q = ArrQuality::from_name(n);
                            let (qid, canonical) = if kind == MediaKind::Movie {
                                (q.radarr_id(), ArrQuality::from_radarr_id(q.radarr_id()))
                            } else {
                                (q.sonarr_id(), ArrQuality::from_sonarr_id(q.sonarr_id()))
                            };
                            if q == ArrQuality::Unknown
                                || canonical != q
                                || !seen_quality_ids.insert(qid)
                            {
                                return Err(invalid());
                            }
                            Ok(q)
                        })
                        .collect::<Result<Vec<_>>>()?
                } else {
                    for n in &entry.qualities {
                        let (qid, _) =
                            canonical_catalog_quality_token(kind, n).ok_or_else(invalid)?;
                        if !seen_quality_ids.insert(qid) {
                            return Err(invalid());
                        }
                    }
                    return Err(MonarrError::Policy(format!(
                        "non-video quality group '{}' for {} is not yet representable; list individual qualities instead",
                        entry.name,
                        kind.as_str()
                    )));
                };
                let id = entry.id.unwrap_or(group);
                if id < 1000 {
                    return Err(invalid());
                }
                group += 1;
                (id, None, members, None)
            };
            if !ids.insert(id) {
                return Err(invalid());
            }
            let allowed = entry.enabled.unwrap_or(true);
            if self
                .upgrade
                .until_quality
                .as_ref()
                .is_some_and(|s| s.eq_ignore_ascii_case(&entry.name))
            {
                if !allowed {
                    return Err(invalid());
                }
                cutoff = Some(id);
            }
            items.push(QualityProfileItem {
                id,
                name: Some(member_labels.unwrap_or(entry.name)),
                quality: single,
                items: members,
                allowed,
                min_size: None,
                max_size: None,
                preferred_size: None,
            });
        }
        let sort_bottom = matches!(self.quality_sort.as_deref(), Some("bottom"));
        let highest = if sort_bottom {
            items.iter().rev().find(|i| i.allowed)
        } else {
            items.iter().find(|i| i.allowed)
        }
        .ok_or_else(invalid)?
        .id;
        if cutoff.is_none() && (self.upgrade.allowed || self.upgrade.until_quality.is_some()) {
            return Err(invalid());
        }
        // Decision engine uses ascending order (lowest -> highest). Reverse top-first lists only.
        if !sort_bottom {
            items.reverse();
        }
        let language = self.language.as_deref().map(Language::from_name);
        if language == Some(Language::Unknown) || (language.is_some() && kind == MediaKind::Tv) {
            return Err(invalid());
        }
        Ok((
            BundleProfile {
                profile: ArrQualityProfile {
                    name: self.name,
                    kind,
                    items,
                    language,
                    id: String::new(),
                    source_app: None,
                    upgrade_allowed: self.upgrade.allowed,
                    cutoff_id: cutoff.unwrap_or(highest),
                    cutoff_format_score: self.upgrade.until_score,
                    min_format_score: self.min_format_score,
                    min_upgrade_format_score: if configarr && !self.upgrade.allowed {
                        1
                    } else {
                        self.upgrade.min_format_score.unwrap_or(1).max(1)
                    },
                    format_scores: BTreeMap::new(),
                    quality_definitions: vec![],
                },
                preserve_increment: configarr
                    && self.upgrade.allowed
                    && self.upgrade.min_format_score.is_none(),
                reset_unmatched: self.reset_unmatched_scores.is_some_and(|r| r.enabled),
                formats: Vec::new(),
            },
            tags,
        ))
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Include {
    template: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Assignment {
    name: String,
    score: Option<i32>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Formats {
    trash_ids: Vec<String>,
    assign_scores_to: Vec<Assignment>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct InlineCustomFormatSpec {
    name: String,
    trash_id: Option<String>,
    #[serde(default, alias = "includeCustomFormatWhenRenaming")]
    include_when_renaming: bool,
    #[serde(default)]
    specifications: Vec<Value>,
    default_score: Option<i32>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct BundleDelayProfileInput {
    name: String,
    order: Option<i32>,
    enable_usenet: Option<bool>,
    enable_torrent: Option<bool>,
    preferred_protocol: Option<String>,
    usenet_delay_mins: Option<u32>,
    torrent_delay_mins: Option<u32>,
    bypass_if_highest_quality: Option<bool>,
    bypass_if_above_custom_format_score: Option<bool>,
    minimum_custom_format_score: Option<i32>,
    bypass_if_lowest_quality: Option<bool>,
    tags: Vec<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct BundleReleaseProfileInput {
    name: String,
    enabled: Option<bool>,
    required: Vec<String>,
    ignored: Vec<String>,
    preferred: Vec<Value>,
    include_preferred_when_renaming: Option<bool>,
    indexer: Option<String>,
    indexer_ids: Vec<String>,
    tags: Vec<String>,
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct Config {
    #[serde(rename = "api_key")]
    _api_key: Option<serde::de::IgnoredAny>,
    #[serde(rename = "base_url")]
    _base_url: Option<serde::de::IgnoredAny>,
    include: Vec<Include>,
    quality_profiles: Vec<Profile>,
    custom_formats: Vec<Formats>,
    custom_format_definitions: Vec<InlineCustomFormatSpec>,
    delay_profiles: Vec<BundleDelayProfileInput>,
    release_profiles: Vec<BundleReleaseProfileInput>,
    tags: Vec<String>,
    target_tags: Vec<String>,
    quality_definition: Option<serde::de::IgnoredAny>,
    media_naming: Option<serde::de::IgnoredAny>,
    delete_old_custom_formats: Option<bool>,
    replace_existing_custom_formats: Option<bool>,
}

fn convert_inline_cf(
    spec: InlineCustomFormatSpec,
    kind: MediaKind,
    source: &str,
) -> Result<CanonicalCustomFormatRow> {
    if !named(&spec.name) {
        return Err(invalid());
    }
    if let Some(ref tid) = spec.trash_id {
        if !identifier(tid) {
            return Err(invalid());
        }
    }
    let raw = json!({
        "name": spec.name,
        "trash_id": spec.trash_id,
        "includeCustomFormatWhenRenaming": spec.include_when_renaming,
        "specifications": spec.specifications,
        "score": spec.default_score,
    });
    let parsed = CustomFormat::from_canonical_or_arr_json(&raw, kind).map_err(|_| invalid())?;
    let id = match &spec.trash_id {
        Some(tid) => format!("bundle:{source}:{}:{tid}", kind.as_str()),
        None => format!("bundle:{source}:{}:{}", kind.as_str(), slugify(&spec.name)),
    };
    Ok(CanonicalCustomFormatRow {
        id,
        name: spec.name,
        kind,
        include_when_renaming: parsed.format.include_when_renaming,
        specifications: parsed.format.specifications,
        trash_id: spec.trash_id,
        default_score: spec.default_score,
        managed_by: source.to_string(),
        trash_scores: BTreeMap::new(),
        updated_at: Utc::now(),
    })
}

fn convert_delay_profiles(
    inputs: Vec<BundleDelayProfileInput>,
    kind: MediaKind,
    source: &str,
    unrepresentable: &mut Vec<UnrepresentableField>,
) -> Result<Vec<DelayProfileRow>> {
    let mut rows = Vec::with_capacity(inputs.len());
    let mut seen_names = HashSet::new();
    for (idx, dp) in inputs.into_iter().enumerate() {
        if !named(&dp.name) || !seen_names.insert(dp.name.to_ascii_lowercase()) {
            return Err(invalid());
        }
        let tags = normalize_tags(&dp.tags)?;
        if dp.bypass_if_lowest_quality.is_some() {
            unrepresentable.push(UnrepresentableField {
                source: source.into(),
                path: format!("delay_profiles[{idx}].bypass_if_lowest_quality"),
                reason: "bypass_if_lowest_quality is unsupported by canonical DelayProfile".into(),
            });
        }
        let preferred = dp.preferred_protocol.unwrap_or_else(|| "usenet".into());
        if !matches!(preferred.as_str(), "usenet" | "torrent") {
            return Err(invalid());
        }
        let order = dp.order.unwrap_or(idx as i32);
        let id = format!("dp:{source}:{}:{}", kind.as_str(), slugify(&dp.name));
        let model = DelayProfile {
            id: id.clone(),
            name: dp.name.clone(),
            kind,
            enable_usenet: dp.enable_usenet.unwrap_or(true),
            enable_torrent: dp.enable_torrent.unwrap_or(true),
            preferred_protocol: preferred,
            usenet_delay_mins: dp.usenet_delay_mins.unwrap_or(0),
            torrent_delay_mins: dp.torrent_delay_mins.unwrap_or(0),
            order,
            bypass_if_highest_quality: dp.bypass_if_highest_quality.unwrap_or(false),
            bypass_if_above_custom_format_score: dp
                .bypass_if_above_custom_format_score
                .unwrap_or(false),
            minimum_custom_format_score: dp.minimum_custom_format_score.unwrap_or(0),
            tags,
        };
        let profile_json = serde_json::to_value(&model).map_err(|_| invalid())?;
        rows.push(DelayProfileRow {
            id,
            name: dp.name,
            kind,
            order_index: order,
            profile_json,
            updated_at: Utc::now(),
        });
    }
    Ok(rows)
}

fn convert_release_profiles(
    inputs: Vec<BundleReleaseProfileInput>,
    kind: MediaKind,
    source: &str,
    unrepresentable: &mut Vec<UnrepresentableField>,
) -> Result<Vec<ReleaseProfileRow>> {
    let mut rows = Vec::with_capacity(inputs.len());
    let mut seen_names = HashSet::new();
    for (idx, rp) in inputs.into_iter().enumerate() {
        if !named(&rp.name) || !seen_names.insert(rp.name.to_ascii_lowercase()) {
            return Err(invalid());
        }
        let tags = normalize_tags(&rp.tags)?;
        if !rp.preferred.is_empty() {
            unrepresentable.push(UnrepresentableField {
                source: source.into(),
                path: format!("release_profiles[{idx}].preferred"),
                reason: "weighted release_profile preferred terms must be supplied as custom formats; ignored in ReleaseProfile".into(),
            });
        }
        if rp.include_preferred_when_renaming.is_some() {
            unrepresentable.push(UnrepresentableField {
                source: source.into(),
                path: format!("release_profiles[{idx}].include_preferred_when_renaming"),
                reason: "include_preferred_when_renaming is only tracked on custom formats".into(),
            });
        }
        let mut indexer_ids = rp.indexer_ids;
        if let Some(ind) = rp.indexer {
            if !named(&ind) {
                return Err(invalid());
            }
            indexer_ids.push(ind);
        }
        let id = format!("rp:{source}:{}:{}", kind.as_str(), slugify(&rp.name));
        let enabled = rp.enabled.unwrap_or(true);
        let model = ReleaseProfile {
            id: id.clone(),
            name: rp.name.clone(),
            kind: MediaKindDefaultWrapper(kind),
            enabled,
            required: rp.required,
            ignored: rp.ignored,
            air_date_restriction: false,
            air_date_grace_period_hours: 0,
            allow_season_pack_without_all_episodes_aired: false,
            indexer_ids,
            tags,
            excluded_tags: Vec::new(),
        };
        let profile_json = serde_json::to_value(&model).map_err(|_| invalid())?;
        rows.push(ReleaseProfileRow {
            id,
            name: rp.name,
            kind,
            enabled,
            profile_json,
            updated_at: Utc::now(),
        });
    }
    Ok(rows)
}

fn yaml_bundle(req: &Request, kind: MediaKind, source: &'static str) -> Result<NormalizedBundle> {
    let yaml = req.document.as_str().ok_or_else(invalid)?;
    reject_yaml_aliases(yaml)?;
    for template in req.templates.values() {
        reject_yaml_aliases(template)?;
    }
    // Accept one complete app instance or its policy fragment.
    let mut value: serde_yaml_ng::Value = serde_yaml_ng::from_str(yaml).map_err(|_| invalid())?;
    if value.get(&req.application).is_some() {
        let apps = value
            .as_mapping()
            .filter(|m| m.len() == 1)
            .ok_or_else(invalid)?;
        let names = apps
            .get(&req.application)
            .and_then(|v| v.as_mapping())
            .filter(|m| m.len() == 1)
            .ok_or_else(invalid)?;
        value = names.get(&req.instance).ok_or_else(invalid)?.clone();
    }
    let mut config: Config = serde_yaml_ng::from_value(value).map_err(|_| invalid())?;
    let mut used = HashSet::new();
    for include in config.include {
        if !identifier(&include.template) || !used.insert(include.template.clone()) {
            return Err(invalid());
        }
        let template = req
            .templates
            .get(&include.template)
            .ok_or_else(|| MonarrError::Policy("missing bundled template".into()))?;
        let extra: Config = serde_yaml_ng::from_str(template).map_err(|_| invalid())?;
        if !extra.include.is_empty() || extra._api_key.is_some() || extra._base_url.is_some() {
            return Err(invalid());
        }
        config.quality_profiles.extend(extra.quality_profiles);
        config.custom_formats.extend(extra.custom_formats);
        config
            .custom_format_definitions
            .extend(extra.custom_format_definitions);
        config.delay_profiles.extend(extra.delay_profiles);
        config.release_profiles.extend(extra.release_profiles);
        config.tags.extend(extra.tags);
        config.target_tags.extend(extra.target_tags);
    }
    if used.len() != req.templates.len() || config.quality_profiles.len() > 32 {
        return Err(invalid());
    }

    let mut unrepresentable_fields = Vec::new();
    if config.quality_definition.is_some() {
        unrepresentable_fields.push(UnrepresentableField {
            source: source.into(),
            path: "quality_definition".into(),
            reason: "quality size ratio overrides are synced via policy_sync_configs, not profile bundles".into(),
        });
    }
    if config.media_naming.is_some() {
        unrepresentable_fields.push(UnrepresentableField {
            source: source.into(),
            path: "media_naming".into(),
            reason: "media_naming presets are applied via Recyclarr YAML config sync".into(),
        });
    }
    if config.delete_old_custom_formats == Some(true) {
        unrepresentable_fields.push(UnrepresentableField {
            source: source.into(),
            path: "delete_old_custom_formats".into(),
            reason: "bundle import never destructively prunes existing custom formats".into(),
        });
    }

    let mut all_tags = Vec::new();
    all_tags.extend(config.tags);
    all_tags.extend(config.target_tags);

    let mut rows = Vec::with_capacity(config.quality_profiles.len());
    for p in config.quality_profiles {
        let (draft, ptags) = p.normalize(kind, true, source, &mut unrepresentable_fields)?;
        all_tags.extend(ptags);
        rows.push(draft);
    }

    let mut inline_cfs = Vec::with_capacity(config.custom_format_definitions.len());
    for spec in config.custom_format_definitions {
        inline_cfs.push(convert_inline_cf(spec, kind, source)?);
    }

    let delay_profiles = convert_delay_profiles(
        config.delay_profiles,
        kind,
        source,
        &mut unrepresentable_fields,
    )?;
    let release_profiles = convert_release_profiles(
        config.release_profiles,
        kind,
        source,
        &mut unrepresentable_fields,
    )?;

    let mut count = 0;
    for block in config.custom_formats {
        if block.trash_ids.is_empty()
            || block.assign_scores_to.is_empty()
            || block.trash_ids.iter().any(|id| !identifier(id))
        {
            return Err(invalid());
        }
        for target in block.assign_scores_to {
            count += block.trash_ids.len();
            if count > 4096 {
                return Err(invalid());
            }
            let row = rows
                .iter_mut()
                .find(|p| p.profile.name == target.name)
                .ok_or_else(invalid)?;
            row.formats.extend(
                block
                    .trash_ids
                    .iter()
                    .map(|id| BundleFormat::TrashId(id.clone(), target.score)),
            );
        }
    }

    Ok(NormalizedBundle {
        source,
        drafts: rows,
        custom_formats: inline_cfs,
        delay_profiles,
        release_profiles,
        target_tags: normalize_tags(&all_tags)?,
        unrepresentable_fields,
    })
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PcdProfile {
    #[serde(rename = "id")]
    _id: u64,
    name: String,
    upgrades_allowed: bool,
    minimum_custom_format_score: i32,
    upgrade_until_score: i32,
    upgrade_score_increment: i32,
    qualities: Vec<PcdQuality>,
    language: Option<PcdLanguage>,
    custom_formats: Vec<PcdFormat>,
    #[serde(default)]
    tags: Vec<String>,
    #[serde(default)]
    custom_format_definitions: Vec<InlineCustomFormatSpec>,
    #[serde(default)]
    delay_profiles: Vec<BundleDelayProfileInput>,
    #[serde(default)]
    release_profiles: Vec<BundleReleaseProfileInput>,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PcdQuality {
    #[serde(rename = "type")]
    ty: String,
    #[serde(rename = "referenceId")]
    _reference_id: u64,
    name: String,
    position: u32,
    enabled: bool,
    upgrade_until: bool,
    #[serde(default)]
    members: Vec<Member>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Member {
    #[serde(rename = "id")]
    _id: u64,
    name: String,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct PcdLanguage {
    #[serde(rename = "id")]
    _id: u64,
    name: String,
    #[serde(rename = "type")]
    ty: String,
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
struct PcdFormat {
    #[serde(rename = "formatId")]
    _id: u64,
    format_name: String,
    score: i32,
}

fn profilarr(document: Value, kind: MediaKind, source: &'static str) -> Result<NormalizedBundle> {
    let p: PcdProfile = serde_json::from_value(document).map_err(|_| invalid())?;
    let mut unrepresentable_fields = Vec::new();
    let mut qualities = Vec::new();
    let mut until_quality = None;
    let mut previous = None;
    for q in p.qualities {
        if previous.is_some_and(|pos| pos >= q.position)
            || !matches!(
                (q.ty.as_str(), q.members.is_empty()),
                ("group", false) | ("quality", true)
            )
        {
            return Err(invalid());
        }
        previous = Some(q.position);
        if q.upgrade_until && until_quality.replace(q.name.clone()).is_some() {
            return Err(invalid());
        }
        qualities.push(Quality {
            id: None,
            name: q.name,
            enabled: Some(q.enabled),
            qualities: q.members.into_iter().map(|m| m.name).collect(),
        });
    }
    let language = match p.language {
        Some(lang) if lang.ty == "simple" => Some(lang.name),
        Some(lang) if matches!(lang.ty.as_str(), "any" | "complex" | "conditional") => {
            unrepresentable_fields.push(UnrepresentableField {
                source: source.into(),
                path: "language".into(),
                reason: format!(
                    "language mode '{}' is simplified or omitted on canonical ArrQualityProfile",
                    lang.ty
                ),
            });
            None
        }
        Some(_) => return Err(invalid()),
        None => None,
    };
    let (mut draft, profile_tags) = Profile {
        name: p.name,
        qualities,
        language,
        quality_sort: None,
        upgrade: Upgrade {
            allowed: p.upgrades_allowed,
            until_quality,
            until_score: p.upgrade_until_score,
            min_format_score: Some(p.upgrade_score_increment),
        },
        min_format_score: p.minimum_custom_format_score,
        reset_unmatched_scores: Some(Reset { enabled: true }),
        tags: p.tags,
        score_set: None,
    }
    .normalize(kind, false, source, &mut unrepresentable_fields)?;

    for cf in p.custom_formats {
        if !named(&cf.format_name) {
            return Err(invalid());
        }
        draft
            .formats
            .push(BundleFormat::Name(cf.format_name, cf.score));
    }
    let custom_formats = p
        .custom_format_definitions
        .into_iter()
        .map(|spec| convert_inline_cf(spec, kind, source))
        .collect::<Result<Vec<_>>>()?;
    let delay_profiles =
        convert_delay_profiles(p.delay_profiles, kind, source, &mut unrepresentable_fields)?;
    let release_profiles = convert_release_profiles(
        p.release_profiles,
        kind,
        source,
        &mut unrepresentable_fields,
    )?;

    Ok(NormalizedBundle {
        source,
        drafts: vec![draft],
        custom_formats,
        delay_profiles,
        release_profiles,
        target_tags: profile_tags,
        unrepresentable_fields,
    })
}

#[derive(Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct DictionarryDocument {
    profiles: Vec<Profile>,
    quality_profiles: Vec<Profile>,
    custom_format_definitions: Vec<InlineCustomFormatSpec>,
    custom_formats: Vec<Formats>,
    delay_profiles: Vec<BundleDelayProfileInput>,
    release_profiles: Vec<BundleReleaseProfileInput>,
    tags: Vec<String>,
    target_tags: Vec<String>,
    media_management: Option<serde::de::IgnoredAny>,
    naming: Option<serde::de::IgnoredAny>,
}

fn dictionarry(req: &Request, kind: MediaKind) -> Result<NormalizedBundle> {
    if req.document.is_string() {
        return yaml_bundle(req, kind, "dictionarry");
    }
    if !req.templates.is_empty() {
        return Err(invalid());
    }
    if req.document.get("qualities").is_some() {
        return profilarr(req.document.clone(), kind, "dictionarry");
    }
    let doc: DictionarryDocument =
        serde_json::from_value(req.document.clone()).map_err(|_| invalid())?;
    let mut unrepresentable_fields = Vec::new();
    if doc.media_management.is_some() {
        unrepresentable_fields.push(UnrepresentableField {
            source: "dictionarry".into(),
            path: "media_management".into(),
            reason: "dictionarry media_management settings are outside canonical scoring bundles"
                .into(),
        });
    }
    if doc.naming.is_some() {
        unrepresentable_fields.push(UnrepresentableField {
            source: "dictionarry".into(),
            path: "naming".into(),
            reason: "dictionarry naming templates map to naming_configs during config sync".into(),
        });
    }
    let combined_profiles: Vec<Profile> = doc
        .profiles
        .into_iter()
        .chain(doc.quality_profiles)
        .collect();
    if combined_profiles.is_empty() || combined_profiles.len() > 32 {
        return Err(invalid());
    }
    let mut all_tags = Vec::new();
    all_tags.extend(doc.tags);
    all_tags.extend(doc.target_tags);

    let mut drafts = Vec::with_capacity(combined_profiles.len());
    for p in combined_profiles {
        let (draft, ptags) = p.normalize(kind, true, "dictionarry", &mut unrepresentable_fields)?;
        all_tags.extend(ptags);
        drafts.push(draft);
    }

    let custom_formats = doc
        .custom_format_definitions
        .into_iter()
        .map(|spec| convert_inline_cf(spec, kind, "dictionarry"))
        .collect::<Result<Vec<_>>>()?;
    let delay_profiles = convert_delay_profiles(
        doc.delay_profiles,
        kind,
        "dictionarry",
        &mut unrepresentable_fields,
    )?;
    let release_profiles = convert_release_profiles(
        doc.release_profiles,
        kind,
        "dictionarry",
        &mut unrepresentable_fields,
    )?;

    let mut count = 0;
    for block in doc.custom_formats {
        if block.trash_ids.is_empty()
            || block.assign_scores_to.is_empty()
            || block.trash_ids.iter().any(|id| !identifier(id))
        {
            return Err(invalid());
        }
        for target in block.assign_scores_to {
            count += block.trash_ids.len();
            if count > 4096 {
                return Err(invalid());
            }
            let row = drafts
                .iter_mut()
                .find(|p| p.profile.name == target.name)
                .ok_or_else(invalid)?;
            row.formats.extend(
                block
                    .trash_ids
                    .iter()
                    .map(|id| BundleFormat::TrashId(id.clone(), target.score)),
            );
        }
    }

    Ok(NormalizedBundle {
        source: "dictionarry",
        drafts,
        custom_formats,
        delay_profiles,
        release_profiles,
        target_tags: normalize_tags(&all_tags)?,
        unrepresentable_fields,
    })
}

#[cfg(test)]
#[path = "bundle_tests.rs"]
mod tests;
