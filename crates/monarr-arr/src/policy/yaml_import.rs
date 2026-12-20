use chrono::Utc;
use monarr_core::{MediaKind, MonarrError, Result};
use monarr_scoring::PolicySyncConfigRow;
use serde::{Deserialize, Serialize};
use serde_json::json;
use std::collections::BTreeMap;

pub const MAX_RECYCLARR_YAML_BYTES: usize = 256 * 1024;

/// Never expand an anchored credential into a field shown in the preview.
/// These profiles need no YAML references. Detect anchor (`&name`) and alias
/// (`*name`) tokens outside quoted strings and `#` comments so titles like `"R&B"`
/// combined with `# ***` comments do not trigger false positives.
pub(super) fn reject_yaml_aliases(yaml: &str) -> Result<()> {
    for raw_line in yaml.lines() {
        let mut in_single = false;
        let mut in_double = false;
        let mut escaped = false;
        let bytes = raw_line.as_bytes();
        let mut i = 0;
        while i < bytes.len() {
            let b = bytes[i];
            if in_single {
                if b == b'\'' {
                    if i + 1 < bytes.len() && bytes[i + 1] == b'\'' {
                        i += 2;
                        continue;
                    }
                    in_single = false;
                }
                i += 1;
                continue;
            }
            if in_double {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    in_double = false;
                }
                i += 1;
                continue;
            }
            match b {
                b'\'' => in_single = true,
                b'"' => in_double = true,
                b'#' if i == 0 || bytes[i - 1].is_ascii_whitespace() => break,
                b'&' | b'*' => {
                    let prev_ok = i == 0
                        || matches!(
                            bytes[i - 1],
                            b' ' | b'\t' | b':' | b'[' | b',' | b'{' | b'-'
                        );
                    let next_ok = i + 1 < bytes.len()
                        && !matches!(
                            bytes[i + 1],
                            b' ' | b'\t' | b'\r' | b'\n' | b',' | b']' | b'}' | b':' | b'*' | b'&'
                        );
                    if prev_ok && next_ok {
                        return Err(MonarrError::Parse(
                            "YAML anchors and aliases are unsupported in policy input".into(),
                        ));
                    }
                }
                _ => {}
            }
            i += 1;
        }
    }
    Ok(())
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct YamlImportResult {
    pub imported_configs: Vec<PolicySyncConfigRow>,
    pub warnings: Vec<String>,
    #[serde(default)]
    pub changed_config_ids: Vec<String>,
    pub preview_diff_ready: bool,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawRecyclarrRoot {
    radarr: BTreeMap<String, RawInstanceConfig>,
    sonarr: BTreeMap<String, RawInstanceConfig>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawInstanceConfig {
    #[allow(dead_code)]
    base_url: Option<String>,
    #[allow(dead_code)]
    api_key: Option<String>,
    delete_old_custom_formats: Option<bool>,
    replace_existing_custom_formats: Option<bool>,
    include: Vec<RawIncludeEntry>,
    quality_definition: Option<RawQualityDefinition>,
    quality_profiles: Vec<RawQualityProfile>,
    custom_formats: Vec<RawCustomFormatBlock>,
    media_naming: Option<RawMediaNaming>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum RawIncludeEntry {
    Simple(String),
    Object {
        template: Option<String>,
        config: Option<String>,
    },
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ParsedQualityDefinitionSpec {
    #[serde(rename = "type")]
    pub def_type: String,
    pub preferred_ratio: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawQualityDefinition {
    #[serde(rename = "type")]
    def_type: Option<String>,
    preferred_ratio: Option<f64>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ParsedResetUnmatched {
    pub enabled: bool,
    pub except: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct ParsedUpgradeSpec {
    pub allowed: Option<bool>,
    pub until_quality: Option<String>,
    pub until_score: Option<i32>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ParsedQualityEntry {
    pub name: String,
    pub enabled: Option<bool>,
    pub qualities: Vec<String>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ParsedQualityProfileSpec {
    pub name: String,
    pub trash_id: Option<String>,
    pub reset_unmatched_scores: Option<ParsedResetUnmatched>,
    pub upgrade: Option<ParsedUpgradeSpec>,
    pub min_format_score: Option<i32>,
    pub min_upgrade_format_score: Option<i32>,
    pub score_set: Option<String>,
    pub quality_sort: Option<String>,
    pub qualities: Vec<ParsedQualityEntry>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawQualityProfile {
    name: Option<String>,
    trash_id: Option<String>,
    reset_unmatched_scores: Option<RawResetUnmatched>,
    upgrade: Option<ParsedUpgradeSpec>,
    min_format_score: Option<i32>,
    min_upgrade_format_score: Option<i32>,
    score_set: Option<String>,
    quality_sort: Option<String>,
    qualities: Vec<RawQualityEntry>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum RawResetUnmatched {
    Bool(bool),
    Obj {
        #[serde(default)]
        enabled: bool,
        #[serde(default)]
        except: Vec<String>,
    },
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum RawQualityEntry {
    Name(String),
    Detailed {
        name: String,
        #[serde(default)]
        enabled: Option<bool>,
        #[serde(default)]
        qualities: Vec<String>,
    },
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ParsedAssignScoresTo {
    pub name: String,
    pub trash_id: Option<String>,
    pub score: Option<i32>,
}

#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(default)]
pub struct ParsedCustomFormatBlock {
    pub trash_ids: Vec<String>,
    pub assign_scores_to: Vec<ParsedAssignScoresTo>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawCustomFormatBlock {
    trash_ids: Vec<String>,
    assign_scores_to: Vec<RawAssignScoresTo>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(untagged, deny_unknown_fields)]
enum RawAssignScoresTo {
    Name(String),
    Obj {
        name: Option<String>,
        trash_id: Option<String>,
        score: Option<i32>,
    },
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawMediaNaming {
    folder: Option<String>,
    movie: Option<RawRadarrMovieNaming>,
    series: Option<String>,
    season: Option<String>,
    episodes: Option<RawSonarrEpisodeNaming>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawRadarrMovieNaming {
    rename: Option<bool>,
    standard: Option<String>,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(default, deny_unknown_fields)]
struct RawSonarrEpisodeNaming {
    rename: Option<bool>,
    standard: Option<String>,
    daily: Option<String>,
    anime: Option<String>,
}

/// Parse Recyclarr v6/v7 `recyclarr.yml` (capped at 256 KiB) into declarative `PolicySyncConfigRow`s.
pub fn parse_recyclarr_yaml(
    yaml: &str,
    source_repo: &str,
    source_branch: &str,
) -> Result<YamlImportResult> {
    if yaml.len() > MAX_RECYCLARR_YAML_BYTES {
        return Err(MonarrError::Policy(format!(
            "payload too large: recyclarr.yml is {} bytes (max {MAX_RECYCLARR_YAML_BYTES} bytes)",
            yaml.len()
        )));
    }
    if yaml.trim().is_empty() {
        return Err(MonarrError::Parse("recyclarr.yml payload is empty".into()));
    }

    reject_yaml_aliases(yaml)?;
    let root: RawRecyclarrRoot = serde_yaml_ng::from_str(yaml).map_err(|e| {
        // Parser diagnostics can quote a secret or endpoint from the input.
        let line = e.location().map_or(0, |loc| loc.line());
        MonarrError::Parse(format!(
            "invalid or unsupported recyclarr.yml field near line {line}"
        ))
    })?;

    let mut imported_configs = Vec::new();
    let mut warnings = Vec::new();
    let now = Utc::now();

    for (instance_name, inst) in root.radarr {
        let row = build_instance_config(
            MediaKind::Movie,
            &instance_name,
            inst,
            source_repo,
            source_branch,
            now,
            &mut warnings,
        );
        imported_configs.push(row);
    }

    for (instance_name, inst) in root.sonarr {
        let row = build_instance_config(
            MediaKind::Tv,
            &instance_name,
            inst,
            source_repo,
            source_branch,
            now,
            &mut warnings,
        );
        imported_configs.push(row);
    }

    if imported_configs.is_empty() {
        return Err(MonarrError::Parse(
            "recyclarr.yml contained neither 'radarr' nor 'sonarr' instance blocks".into(),
        ));
    }

    Ok(YamlImportResult {
        changed_config_ids: imported_configs.iter().map(|row| row.id.clone()).collect(),
        imported_configs,
        preview_diff_ready: warnings.is_empty(),
        warnings,
    })
}

#[allow(clippy::too_many_arguments)]
fn build_instance_config(
    kind: MediaKind,
    instance_name: &str,
    inst: RawInstanceConfig,
    source_repo: &str,
    source_branch: &str,
    now: chrono::DateTime<Utc>,
    warnings: &mut Vec<String>,
) -> PolicySyncConfigRow {
    if instance_name.trim().is_empty()
        || inst.quality_profiles.iter().any(|p| p.name.as_deref().is_none_or(|v| v.trim().is_empty())
            && p.trash_id.as_deref().is_none_or(|v| v.trim().is_empty()))
        || inst.custom_formats.iter().any(|cf| cf.trash_ids.is_empty() || cf.trash_ids.iter().any(|id|id.trim().is_empty()))
        || inst.include.iter().any(|inc| matches!(inc, RawIncludeEntry::Object {template,config} if template.is_some() == config.is_some()))
    {
        warnings.push("unresolved or ambiguous policy inputs".into());
    }
    let mut def_type = inst
        .quality_definition
        .as_ref()
        .and_then(|q| q.def_type.clone());
    let preferred_ratio = inst
        .quality_definition
        .as_ref()
        .and_then(|q| q.preferred_ratio);

    let mut profiles: Vec<ParsedQualityProfileSpec> = inst
        .quality_profiles
        .into_iter()
        .filter_map(|rp| {
            let name = rp
                .name
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(ToOwned::to_owned)
                .or_else(|| rp.trash_id.clone())?;
            let reset = rp.reset_unmatched_scores.map(|r| match r {
                RawResetUnmatched::Bool(enabled) => ParsedResetUnmatched {
                    enabled,
                    except: Vec::new(),
                },
                RawResetUnmatched::Obj { enabled, except } => {
                    ParsedResetUnmatched { enabled, except }
                }
            });
            let qualities = rp
                .qualities
                .into_iter()
                .map(|q| match q {
                    RawQualityEntry::Name(n) => ParsedQualityEntry {
                        name: n,
                        enabled: Some(true),
                        qualities: Vec::new(),
                    },
                    RawQualityEntry::Detailed {
                        name,
                        enabled,
                        qualities,
                    } => ParsedQualityEntry {
                        name,
                        enabled,
                        qualities,
                    },
                })
                .collect();
            Some(ParsedQualityProfileSpec {
                name,
                trash_id: rp.trash_id,
                reset_unmatched_scores: reset,
                upgrade: rp.upgrade,
                min_format_score: rp.min_format_score,
                min_upgrade_format_score: rp.min_upgrade_format_score,
                score_set: rp.score_set,
                quality_sort: rp.quality_sort,
                qualities,
            })
        })
        .collect();

    let mut cf_blocks: Vec<ParsedCustomFormatBlock> = inst
        .custom_formats
        .into_iter()
        .map(|cb| ParsedCustomFormatBlock {
            trash_ids: cb
                .trash_ids
                .into_iter()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty())
                .collect(),
            assign_scores_to: cb
                .assign_scores_to
                .into_iter()
                .filter_map(|a| match a {
                    RawAssignScoresTo::Name(n) => Some(ParsedAssignScoresTo {
                        name: n,
                        trash_id: None,
                        score: None,
                    }),
                    RawAssignScoresTo::Obj {
                        name,
                        trash_id,
                        score,
                    } => {
                        let resolved = name.or_else(|| trash_id.clone())?;
                        Some(ParsedAssignScoresTo {
                            name: resolved,
                            trash_id,
                            score,
                        })
                    }
                })
                .collect(),
        })
        .collect();

    let mut template_includes = Vec::new();
    for inc in inst.include {
        match inc {
            RawIncludeEntry::Simple(tpl) => {
                apply_include_template(
                    kind,
                    instance_name,
                    &tpl,
                    &mut def_type,
                    &mut profiles,
                    &mut cf_blocks,
                    &mut template_includes,
                    warnings,
                );
            }
            RawIncludeEntry::Object { template, config } => {
                if let Some(tpl) = template {
                    apply_include_template(
                        kind,
                        instance_name,
                        &tpl,
                        &mut def_type,
                        &mut profiles,
                        &mut cf_blocks,
                        &mut template_includes,
                        warnings,
                    );
                }
                if let Some(cfg_path) = config {
                    warnings.push(format!(
                        "[{instance_name}] local include config '{cfg_path}' cannot be read from disk; inline its rules into the config"
                    ));
                }
            }
        }
    }

    let naming_preset_json = match (kind, inst.media_naming) {
        (MediaKind::Movie, Some(mn)) => json!({
            "folder": mn.folder,
            "rename": mn.movie.as_ref().and_then(|m| m.rename),
            "standard": mn.movie.as_ref().and_then(|m| m.standard.clone()),
            "preferred_ratio": preferred_ratio,
        }),
        (_, Some(mn)) => json!({
            "series": mn.series,
            "season": mn.season,
            "rename": mn.episodes.as_ref().and_then(|e| e.rename),
            "standard": mn.episodes.as_ref().and_then(|e| e.standard.clone()),
            "daily": mn.episodes.as_ref().and_then(|e| e.daily.clone()),
            "anime": mn.episodes.as_ref().and_then(|e| e.anime.clone()),
            "preferred_ratio": preferred_ratio,
        }),
        (_, None) => json!({ "preferred_ratio": preferred_ratio }),
    };

    let cf_payload = json!({
        "blocks": cf_blocks,
        "templates": template_includes,
    });

    PolicySyncConfigRow {
        id: format!("yaml:{}:{}", kind.as_str(), slugify_cfg_id(instance_name)),
        name: instance_name.to_string(),
        kind,
        enabled: true,
        source_repo: source_repo.to_string(),
        source_branch: source_branch.to_string(),
        delete_old_custom_formats: inst.delete_old_custom_formats.unwrap_or(false),
        replace_existing_custom_formats: inst.replace_existing_custom_formats.unwrap_or(true),
        quality_definition_type: def_type,
        naming_preset_json,
        quality_profiles_json: serde_json::to_value(&profiles).unwrap_or_else(|_| json!([])),
        custom_formats_json: cf_payload,
        raw_yaml: None,
        updated_at: now,
    }
}

#[allow(clippy::too_many_arguments)]
fn apply_include_template(
    kind: MediaKind,
    instance_name: &str,
    template: &str,
    def_type: &mut Option<String>,
    profiles: &mut Vec<ParsedQualityProfileSpec>,
    cf_blocks: &mut Vec<ParsedCustomFormatBlock>,
    template_includes: &mut Vec<String>,
    warnings: &mut Vec<String>,
) {
    let t = template.trim();
    if t.is_empty() {
        return;
    }
    let tl = t.to_ascii_lowercase();
    if let Some(qdef) = tl.strip_prefix("radarr-quality-definition-") {
        if kind == MediaKind::Movie && def_type.is_none() {
            *def_type = Some(qdef.to_string());
        }
        return;
    }
    if let Some(qdef) = tl.strip_prefix("sonarr-quality-definition-") {
        if kind != MediaKind::Movie && def_type.is_none() {
            *def_type = Some(qdef.to_string());
        }
        return;
    }
    match tl.as_str() {
        "radarr-quality-profile-hd-bluray-web" => {
            if !profiles
                .iter()
                .any(|p| p.name.eq_ignore_ascii_case("HD Bluray + WEB"))
            {
                profiles.push(ParsedQualityProfileSpec {
                    name: "HD Bluray + WEB".into(),
                    trash_id: Some("d1d67249d3890e49bc12e275d989a7e9".into()),
                    upgrade: Some(ParsedUpgradeSpec {
                        allowed: Some(true),
                        until_quality: Some("Bluray-1080p".into()),
                        until_score: Some(10000),
                    }),
                    min_format_score: Some(0),
                    min_upgrade_format_score: Some(1),
                    ..Default::default()
                });
            }
        }
        "radarr-quality-profile-uhd-bluray-web" => {
            if !profiles
                .iter()
                .any(|p| p.name.eq_ignore_ascii_case("UHD Bluray + WEB"))
            {
                profiles.push(ParsedQualityProfileSpec {
                    name: "UHD Bluray + WEB".into(),
                    trash_id: Some("64fb5f9858489bdac2af690e27c8f42f".into()),
                    upgrade: Some(ParsedUpgradeSpec {
                        allowed: Some(true),
                        until_quality: Some("Remux-2160p".into()),
                        until_score: Some(10000),
                    }),
                    min_format_score: Some(0),
                    min_upgrade_format_score: Some(1),
                    ..Default::default()
                });
            }
        }
        "sonarr-v4-quality-profile-web-1080p" => {
            if !profiles
                .iter()
                .any(|p| p.name.eq_ignore_ascii_case("WEB-1080p"))
            {
                profiles.push(ParsedQualityProfileSpec {
                    name: "WEB-1080p".into(),
                    trash_id: Some("72dae194fc92bf828f32cde7744e51a1".into()),
                    upgrade: Some(ParsedUpgradeSpec {
                        allowed: Some(true),
                        until_quality: Some("WEB 1080p".into()),
                        until_score: Some(10000),
                    }),
                    min_format_score: Some(0),
                    min_upgrade_format_score: Some(1),
                    ..Default::default()
                });
            }
        }
        "sonarr-v4-quality-profile-web-2160p" => {
            if !profiles
                .iter()
                .any(|p| p.name.eq_ignore_ascii_case("WEB-2160p"))
            {
                profiles.push(ParsedQualityProfileSpec {
                    name: "WEB-2160p".into(),
                    trash_id: Some("d1498e7d189fbe6c7110ceaabb7473e6".into()),
                    upgrade: Some(ParsedUpgradeSpec {
                        allowed: Some(true),
                        until_quality: Some("WEB 2160p".into()),
                        until_score: Some(10000),
                    }),
                    min_format_score: Some(0),
                    min_upgrade_format_score: Some(1),
                    ..Default::default()
                });
            }
        }
        "radarr-custom-formats-hd-bluray-web" => {
            cf_blocks.push(ParsedCustomFormatBlock {
                trash_ids: vec![
                    "496f355514737f7d83bf7aa4d24f8169".into(),
                    "ed38b889b31be83fda192888e2286d83".into(),
                    "90a6f9a284dff5103f6346090e6280c8".into(),
                ],
                assign_scores_to: vec![ParsedAssignScoresTo {
                    name: "HD Bluray + WEB".into(),
                    trash_id: None,
                    score: None,
                }],
            });
        }
        "sonarr-v4-custom-formats-web-1080p" => {
            cf_blocks.push(ParsedCustomFormatBlock {
                trash_ids: vec![
                    "85c61753df5da1fb2aab6f2a47426b09".into(),
                    "32b367365729d530ca1c124a0b180c64".into(),
                    "d660701077794679fd59e8bdf4ce3a29".into(),
                ],
                assign_scores_to: vec![ParsedAssignScoresTo {
                    name: "WEB-1080p".into(),
                    trash_id: None,
                    score: None,
                }],
            });
        }
        _ => {
            template_includes.push(t.to_string());
            warnings.push(format!(
                "[{instance_name}] include template '{t}' has no built-in offline expansion and will rely on remote TRaSH template/CF lookup or explicit custom_formats"
            ));
        }
    }
}

fn slugify_cfg_id(name: &str) -> String {
    let mut out = String::with_capacity(name.len());
    let mut prev_dash = false;
    for ch in name.chars() {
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
        "instance".to_string()
    } else {
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_mediacenter_style_recyclarr_yaml_and_enforces_256k_cap() {
        let yaml = r#"
radarr:
  movies-main:
    base_url: http://radarr:7878
    api_key: secret-ignored
    delete_old_custom_formats: true
    replace_existing_custom_formats: true
    include:
      - template: radarr-quality-definition-movie
    quality_definition:
      type: movie
      preferred_ratio: 0.75
    quality_profiles:
      - name: HD-720p First Movies
        reset_unmatched_scores:
          enabled: true
          except:
            - "User Custom"
        upgrade:
          allowed: true
          until_quality: Bluray-1080p
          until_score: 10000
        min_format_score: 0
        min_upgrade_format_score: 1
        score_set: default
        qualities:
          - name: Bluray-1080p
          - name: WEB 1080p
            qualities:
              - WEBDL-1080p
              - WEBRip-1080p
          - name: Bluray-720p
    custom_formats:
      - trash_ids:
          - 496f355514737f7d83bf7aa4d24f8169
          - ed38b889b31be83fda192888e2286d83
        assign_scores_to:
          - name: HD-720p First Movies
            score: 777
    media_naming:
      folder: plex-tmdb
      movie:
        rename: true
        standard: plex-tmdb

sonarr:
  tv-main:
    base_url: http://sonarr:8989
    api_key: secret-ignored
    delete_old_custom_formats: true
    quality_definition:
      type: series
    quality_profiles:
      - name: HD-720p First TV
        upgrade:
          allowed: true
          until_quality: WEB 1080p
          until_score: 10000
    custom_formats:
      - trash_ids:
          - 85c61753df5da1fb2aab6f2a47426b09
        assign_scores_to:
          - name: HD-720p First TV
    media_naming:
      series: plex-tvdb
      season: default
      episodes:
        rename: true
        standard: default
        daily: default
        anime: default
"#;
        let parsed = parse_recyclarr_yaml(yaml, "TRaSH-Guides/Guides", "master").unwrap();
        assert!(parsed.preview_diff_ready);
        assert!(parsed
            .imported_configs
            .iter()
            .all(|row| row.raw_yaml.is_none()));
        assert!(!serde_json::to_string(&parsed)
            .unwrap()
            .contains("secret-ignored"));
        assert_eq!(parsed.imported_configs.len(), 2);

        let mv = parsed
            .imported_configs
            .iter()
            .find(|c| c.kind == MediaKind::Movie)
            .unwrap();
        assert_eq!(mv.name, "movies-main");
        assert!(mv.delete_old_custom_formats);
        assert_eq!(mv.quality_definition_type.as_deref(), Some("movie"));
        assert_eq!(mv.naming_preset_json["preferred_ratio"], 0.75);
        assert_eq!(mv.quality_profiles_json[0]["name"], "HD-720p First Movies");

        let oversized = "x".repeat(MAX_RECYCLARR_YAML_BYTES + 1);
        assert!(parse_recyclarr_yaml(&oversized, "TRaSH-Guides/Guides", "master").is_err());
    }
}
