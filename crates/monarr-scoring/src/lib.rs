use regex::Regex;
use serde::{Deserialize, Serialize};
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resolution {
    Unknown,
    R480p,
    R576p,
    R720p,
    R1080p,
    R2160p,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MediaSource {
    Unknown,
    Cam,
    Dvd,
    Hdtv,
    WebRip,
    WebDl,
    BluRay,
    Remux,
    Cd,
    Vinyl,
    WebAudio,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum VideoCodec {
    Unknown,
    Xvid,
    H264,
    Hevc,
    Av1,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HdrFormat {
    Sdr,
    Hdr10,
    Hdr10Plus,
    DolbyVision,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioFormat {
    Unknown,
    Aac,
    Mp3320,
    Ac3,
    Ddp,
    DdpAtmos,
    Dts,
    DtsHdMa,
    TrueHd,
    TrueHdAtmos,
    Flac,
    Flac24,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedRelease {
    pub raw_title: String,
    pub clean_title: String,
    pub year: Option<u16>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub is_season_pack: bool,
    pub resolution: Resolution,
    pub source: MediaSource,
    pub video_codec: VideoCodec,
    pub hdr: HdrFormat,
    pub audio: AudioFormat,
    pub release_group: Option<String>,
    pub is_proper: bool,
    pub is_repack: bool,
    pub is_lossless_audio: bool,
    pub quality_label: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomFormatRule {
    pub name: String,
    pub pattern: String,
    pub score: i32,
    #[serde(default)]
    pub required: bool,
    #[serde(default)]
    pub banned: bool,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QualityProfile {
    pub name: String,
    pub min_score: i32,
    pub cutoff_score: i32,
    pub allowed_resolutions: Vec<Resolution>,
    pub custom_formats: Vec<CustomFormatRule>,
}

impl QualityProfile {
    pub fn preset(name: &str) -> Self {
        match name.trim().to_ascii_lowercase().as_str() {
            "uhd-remux" | "2160p" => Self {
                name: "uhd-remux".into(),
                min_score: 500,
                cutoff_score: 2500,
                allowed_resolutions: vec![Resolution::R2160p, Resolution::R1080p],
                custom_formats: vec![
                    CustomFormatRule {
                        name: "REMUX".into(),
                        pattern: r"(?i)\bremux\b".into(),
                        score: 800,
                        required: false,
                        banned: false,
                    },
                    CustomFormatRule {
                        name: "Dolby Vision".into(),
                        pattern: r"(?i)\b(dv|dovi|dolby[\.\s-]?vision)\b".into(),
                        score: 400,
                        required: false,
                        banned: false,
                    },
                    CustomFormatRule {
                        name: "TrueHD Atmos".into(),
                        pattern: r"(?i)truehd.*atmos|atmos.*truehd".into(),
                        score: 350,
                        required: false,
                        banned: false,
                    },
                    CustomFormatRule {
                        name: "CAM/TS Ban".into(),
                        pattern: r"(?i)\b(cam|hdcam|telesync|hdts|ts)\b".into(),
                        score: -10000,
                        required: false,
                        banned: true,
                    },
                ],
            },
            "lossless-flac" | "music" => Self {
                name: "lossless-flac".into(),
                min_score: 200,
                cutoff_score: 1200,
                allowed_resolutions: vec![Resolution::Unknown],
                custom_formats: vec![
                    CustomFormatRule {
                        name: "FLAC 24-bit".into(),
                        pattern: r"(?i)flac.*24[\s-]?bit|24[\s-]?bit.*flac".into(),
                        score: 600,
                        required: false,
                        banned: false,
                    },
                    CustomFormatRule {
                        name: "FLAC".into(),
                        pattern: r"(?i)\bflac\b".into(),
                        score: 400,
                        required: false,
                        banned: false,
                    },
                    CustomFormatRule {
                        name: "Log + Cue".into(),
                        pattern: r"(?i)\blog\b.*\bcue\b|\bcue\b.*\blog\b".into(),
                        score: 150,
                        required: false,
                        banned: false,
                    },
                ],
            },
            _ => Self {
                name: "default".into(),
                min_score: 100,
                cutoff_score: 1800,
                allowed_resolutions: vec![
                    Resolution::R2160p,
                    Resolution::R1080p,
                    Resolution::R720p,
                ],
                custom_formats: vec![
                    CustomFormatRule {
                        name: "REMUX".into(),
                        pattern: r"(?i)\bremux\b".into(),
                        score: 500,
                        required: false,
                        banned: false,
                    },
                    CustomFormatRule {
                        name: "HDR / DV".into(),
                        pattern: r"(?i)\b(dv|dovi|hdr10\+?|hdr)\b".into(),
                        score: 200,
                        required: false,
                        banned: false,
                    },
                    CustomFormatRule {
                        name: "PROPER/REPACK".into(),
                        pattern: r"(?i)\b(proper|repack)\b".into(),
                        score: 75,
                        required: false,
                        banned: false,
                    },
                    CustomFormatRule {
                        name: "CAM/TS Ban".into(),
                        pattern: r"(?i)\b(cam|hdcam|telesync|hdts)\b".into(),
                        score: -10000,
                        required: false,
                        banned: true,
                    },
                ],
            },
        }
    }

    /// Import TRaSH Guides custom format JSON into a `QualityProfile`.
    /// Accepts:
    /// - A single TRaSH custom format object (`{"name": ..., "specifications": [...]}`)
    /// - A JSON array of TRaSH custom format objects
    /// - A profile wrapper (`{"name": ..., "min_score": ..., "cutoff_score": ..., "custom_formats": [...]}`)
    pub fn from_trash_json(profile_name: &str, json_str: &str) -> monarr_core::Result<Self> {
        let root: serde_json::Value = serde_json::from_str(json_str)
            .map_err(|e| monarr_core::MonarrError::Parse(format!("invalid TRaSH JSON: {e}")))?;

        let (resolved_name, min_score, cutoff_score, cf_items): (
            String,
            i32,
            i32,
            Vec<&serde_json::Value>,
        ) = match &root {
            serde_json::Value::Array(arr) => {
                (profile_name.to_string(), 0, 1800, arr.iter().collect())
            }
            serde_json::Value::Object(obj) => {
                if let Some(arr) = obj.get("custom_formats").and_then(|v| v.as_array()) {
                    let name = obj
                        .get("name")
                        .and_then(|v| v.as_str())
                        .unwrap_or(profile_name)
                        .to_string();
                    let min_s = obj
                        .get("min_score")
                        .and_then(|v| v.as_i64())
                        .and_then(|v| i32::try_from(v).ok())
                        .unwrap_or(0);
                    let cutoff_s = obj
                        .get("cutoff_score")
                        .and_then(|v| v.as_i64())
                        .and_then(|v| i32::try_from(v).ok())
                        .unwrap_or(1800);
                    (name, min_s, cutoff_s, arr.iter().collect())
                } else {
                    (profile_name.to_string(), 0, 1800, vec![&root])
                }
            }
            _ => {
                return Err(monarr_core::MonarrError::Parse(
                    "TRaSH JSON must be an object or array of custom formats".into(),
                ));
            }
        };

        let mut custom_formats = Vec::new();
        for cf in cf_items {
            let Some(cf_obj) = cf.as_object() else {
                continue;
            };
            let cf_name = cf_obj
                .get("name")
                .and_then(|v| v.as_str())
                .unwrap_or("TRaSH Format");
            let base_score = cf_obj
                .get("score")
                .and_then(|v| v.as_i64())
                .or_else(|| {
                    cf_obj
                        .get("trash_scores")
                        .and_then(|ts| ts.get("default"))
                        .and_then(|v| v.as_i64())
                })
                .and_then(|v| i32::try_from(v).ok())
                .unwrap_or(100);

            let Some(specs) = cf_obj.get("specifications").and_then(|v| v.as_array()) else {
                continue;
            };
            for spec in specs {
                let Some(raw_pat) = spec
                    .get("fields")
                    .and_then(|f| f.get("value"))
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.trim().is_empty())
                else {
                    continue;
                };

                let ci_pat = if raw_pat.starts_with("(?") {
                    raw_pat.to_string()
                } else {
                    format!("(?i){raw_pat}")
                };
                let valid_pat = if Regex::new(&ci_pat).is_ok() {
                    ci_pat
                } else if Regex::new(raw_pat).is_ok() {
                    raw_pat.to_string()
                } else {
                    continue;
                };

                let spec_name = spec
                    .get("name")
                    .and_then(|v| v.as_str())
                    .filter(|s| !s.is_empty());
                let rule_name = match spec_name {
                    Some(sn) if sn != cf_name => format!("{cf_name}: {sn}"),
                    _ => cf_name.to_string(),
                };
                let negate = spec
                    .get("negate")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let required = spec
                    .get("required")
                    .and_then(|v| v.as_bool())
                    .unwrap_or(false);
                let score = if negate && base_score > 0 {
                    -base_score
                } else {
                    base_score
                };
                let banned = score <= -1000;

                custom_formats.push(CustomFormatRule {
                    name: rule_name,
                    pattern: valid_pat,
                    score,
                    required: required && !negate && !banned,
                    banned,
                });
            }
        }

        if custom_formats.is_empty() {
            return Err(monarr_core::MonarrError::Parse(
                "no valid regex specifications found in TRaSH JSON".into(),
            ));
        }

        Ok(Self {
            name: resolved_name,
            min_score,
            cutoff_score,
            allowed_resolutions: Vec::new(),
            custom_formats,
        })
    }
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CustomFormatHit {
    pub name: String,
    pub score: i32,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ScoreExplanation {
    pub parsed: ParsedRelease,
    pub profile: String,
    pub accepted: bool,
    pub meets_cutoff: bool,
    pub base_quality_score: i32,
    pub custom_format_score: i32,
    pub total_score: i32,
    pub hits: Vec<CustomFormatHit>,
    pub reject_reasons: Vec<String>,
}

fn re_se() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\bS(\d{1,2})(?:E(\d{1,3}))?\b").unwrap())
}

fn re_year() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\b(19\d{2}|20\d{2})\b").unwrap())
}

fn re_group() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"-([A-Za-z0-9]{2,20})(?:\.[a-z0-9]{2,4})?$").unwrap())
}

pub fn parse_release(raw_title: &str) -> ParsedRelease {
    let lower = raw_title.to_ascii_lowercase();

    let (season, episode, is_season_pack) = if let Some(cap) = re_se().captures(raw_title) {
        let s = cap.get(1).and_then(|m| m.as_str().parse::<u32>().ok());
        let e = cap.get(2).and_then(|m| m.as_str().parse::<u32>().ok());
        (s, e, s.is_some() && e.is_none())
    } else {
        (None, None, false)
    };

    let year = re_year()
        .captures(raw_title)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<u16>().ok());

    let resolution = if lower.contains("2160p") || lower.contains("4k") || lower.contains("uhd") {
        Resolution::R2160p
    } else if lower.contains("1080p") || lower.contains("1080i") {
        Resolution::R1080p
    } else if lower.contains("720p") {
        Resolution::R720p
    } else if lower.contains("576p") {
        Resolution::R576p
    } else if lower.contains("480p") {
        Resolution::R480p
    } else {
        Resolution::Unknown
    };

    let source = if lower.contains("remux") {
        MediaSource::Remux
    } else if lower.contains("bluray") || lower.contains("blu-ray") || lower.contains("bdrip") {
        MediaSource::BluRay
    } else if lower.contains("web-dl") || lower.contains("webdl") || lower.contains("web.dl") {
        MediaSource::WebDl
    } else if lower.contains("webrip") || lower.contains("web-rip") {
        MediaSource::WebRip
    } else if lower.contains("hdtv") {
        MediaSource::Hdtv
    } else if lower.contains("dvdrip") || lower.contains("dvd") {
        MediaSource::Dvd
    } else if lower.contains("cam") || lower.contains("telesync") || lower.contains("hdts") {
        MediaSource::Cam
    } else if lower.contains("vinyl") {
        MediaSource::Vinyl
    } else if lower.contains("[cd") || lower.contains(" cd ") {
        MediaSource::Cd
    } else if lower.contains("flac") && lower.contains("web") {
        MediaSource::WebAudio
    } else {
        MediaSource::Unknown
    };

    let video_codec = if lower.contains("av1") {
        VideoCodec::Av1
    } else if lower.contains("x265")
        || lower.contains("h265")
        || lower.contains("h.265")
        || lower.contains("hevc")
    {
        VideoCodec::Hevc
    } else if lower.contains("x264")
        || lower.contains("h264")
        || lower.contains("h.264")
        || lower.contains("avc")
    {
        VideoCodec::H264
    } else if lower.contains("xvid") {
        VideoCodec::Xvid
    } else {
        VideoCodec::Unknown
    };

    let hdr = if lower.contains("dv")
        || lower.contains("dovi")
        || lower.contains("dolby.vision")
        || lower.contains("dolby vision")
    {
        HdrFormat::DolbyVision
    } else if lower.contains("hdr10+") || lower.contains("hdr10plus") {
        HdrFormat::Hdr10Plus
    } else if lower.contains("hdr10") || lower.contains("hdr") {
        HdrFormat::Hdr10
    } else {
        HdrFormat::Sdr
    };

    let audio = if lower.contains("truehd") && lower.contains("atmos") {
        AudioFormat::TrueHdAtmos
    } else if lower.contains("truehd") {
        AudioFormat::TrueHd
    } else if lower.contains("dts-hd") || lower.contains("dtshd") || lower.contains("dts.hd") {
        AudioFormat::DtsHdMa
    } else if (lower.contains("ddp") || lower.contains("dd+") || lower.contains("eac3"))
        && lower.contains("atmos")
    {
        AudioFormat::DdpAtmos
    } else if lower.contains("ddp") || lower.contains("dd+") || lower.contains("eac3") {
        AudioFormat::Ddp
    } else if lower.contains("flac") && lower.contains("24") {
        AudioFormat::Flac24
    } else if lower.contains("flac") {
        AudioFormat::Flac
    } else if lower.contains("dts") {
        AudioFormat::Dts
    } else if lower.contains("ac3") || lower.contains("dd5.1") {
        AudioFormat::Ac3
    } else if lower.contains("320") && lower.contains("mp3") {
        AudioFormat::Mp3320
    } else if lower.contains("aac") {
        AudioFormat::Aac
    } else {
        AudioFormat::Unknown
    };

    let release_group = re_group()
        .captures(raw_title.trim())
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string());

    let is_proper = lower.contains("proper");
    let is_repack = lower.contains("repack");
    let is_lossless_audio = matches!(
        audio,
        AudioFormat::Flac
            | AudioFormat::Flac24
            | AudioFormat::TrueHd
            | AudioFormat::TrueHdAtmos
            | AudioFormat::DtsHdMa
    );

    // Build clean title by trimming at year or SxxExx or resolution token.
    let mut clean = raw_title.replace(['.', '_'], " ");
    for marker in [
        "2160p", "1080p", "720p", "480p", "REMUX", "BluRay", "WEB-DL", "FLAC",
    ] {
        if let Some(pos) = clean
            .to_ascii_lowercase()
            .find(&marker.to_ascii_lowercase())
        {
            clean.truncate(pos);
        }
    }
    if let Some(cap) = re_se().find(&clean) {
        clean.truncate(cap.start());
    }
    let clean_title = clean.trim().trim_end_matches(['-', '(']).trim().to_string();

    let quality_label = format!("{resolution:?}-{source:?}");

    ParsedRelease {
        raw_title: raw_title.to_string(),
        clean_title,
        year,
        season,
        episode,
        is_season_pack,
        resolution,
        source,
        video_codec,
        hdr,
        audio,
        release_group,
        is_proper,
        is_repack,
        is_lossless_audio,
        quality_label,
    }
}

pub fn evaluate_release(raw_title: &str, profile: &QualityProfile) -> ScoreExplanation {
    let parsed = parse_release(raw_title);
    let mut reject_reasons = Vec::new();

    if !profile.allowed_resolutions.is_empty()
        && !profile.allowed_resolutions.contains(&parsed.resolution)
    {
        reject_reasons.push(format!(
            "resolution {:?} not allowed in profile '{}'",
            parsed.resolution, profile.name
        ));
    }

    let res_score = match parsed.resolution {
        Resolution::R2160p => 1000,
        Resolution::R1080p => 750,
        Resolution::R720p => 450,
        Resolution::R576p => 250,
        Resolution::R480p => 150,
        Resolution::Unknown => 50,
    };
    let src_score = match parsed.source {
        MediaSource::Remux => 600,
        MediaSource::BluRay => 450,
        MediaSource::WebDl => 350,
        MediaSource::WebRip => 250,
        MediaSource::Hdtv => 150,
        MediaSource::Dvd => 100,
        MediaSource::Cd | MediaSource::Vinyl | MediaSource::WebAudio => 300,
        MediaSource::Cam => -5000,
        MediaSource::Unknown => 0,
    };
    let base_quality_score = res_score + src_score;

    let mut custom_format_score = 0i32;
    let mut hits = Vec::new();
    for rule in &profile.custom_formats {
        let Ok(re) = Regex::new(&rule.pattern) else {
            continue;
        };
        let matched = re.is_match(raw_title);
        if matched {
            custom_format_score += rule.score;
            hits.push(CustomFormatHit {
                name: rule.name.clone(),
                score: rule.score,
            });
            if rule.banned {
                reject_reasons.push(format!("matched banned custom format '{}'", rule.name));
            }
        } else if rule.required {
            reject_reasons.push(format!("missing required custom format '{}'", rule.name));
        }
    }

    let total_score = base_quality_score + custom_format_score;
    if total_score < profile.min_score {
        reject_reasons.push(format!(
            "score {total_score} below profile min_score {}",
            profile.min_score
        ));
    }

    let accepted = reject_reasons.is_empty();
    let meets_cutoff = accepted && total_score >= profile.cutoff_score;

    ScoreExplanation {
        parsed,
        profile: profile.name.clone(),
        accepted,
        meets_cutoff,
        base_quality_score,
        custom_format_score,
        total_score,
        hits,
        reject_reasons,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_and_scores_uhd_remux_vs_cam() {
        let profile = QualityProfile::preset("uhd-remux");
        let good = evaluate_release(
            "Dune.Part.Two.2024.2160p.UHD.BluRay.REMUX.DV.TrueHD.Atmos-FraMeSToR",
            &profile,
        );
        assert!(good.accepted);
        assert!(good.meets_cutoff);
        assert_eq!(good.parsed.resolution, Resolution::R2160p);
        assert_eq!(good.parsed.source, MediaSource::Remux);
        assert_eq!(good.parsed.hdr, HdrFormat::DolbyVision);
        assert_eq!(good.parsed.audio, AudioFormat::TrueHdAtmos);
        assert_eq!(good.parsed.release_group.as_deref(), Some("FraMeSToR"));

        let bad = evaluate_release("Dune.Part.Two.2024.1080p.HDCAM-BAD", &profile);
        assert!(!bad.accepted);
        assert!(!bad.reject_reasons.is_empty());
    }

    #[test]
    fn parses_tv_episode_and_season_pack() {
        let ep = parse_release("Severance.S02E04.1080p.WEB-DL.DDP5.1.Atmos.H.264-NTb");
        assert_eq!(ep.season, Some(2));
        assert_eq!(ep.episode, Some(4));
        assert!(!ep.is_season_pack);

        let pack = parse_release("Severance.S01.2160p.WEB-DL.DDP5.1.DV.HEVC-FLUX");
        assert_eq!(pack.season, Some(1));
        assert_eq!(pack.episode, None);
        assert!(pack.is_season_pack);
    }

    #[test]
    fn imports_trash_guides_custom_format_json_and_scores_releases() {
        let trash_json = r#"[
            {
                "trash_id": "496f355514737f7d83bf7aa4d24f8169",
                "name": "TrueHD ATMOS",
                "trash_scores": { "default": 500 },
                "specifications": [
                    {
                        "name": "TrueHD ATMOS",
                        "implementation": "ReleaseTitleSpecification",
                        "negate": false,
                        "required": false,
                        "fields": { "value": "\\bTrueHD\\b.*\\bAtmos\\b" }
                    }
                ]
            },
            {
                "trash_id": "ed38b889b31be83fda192888e2286d83",
                "name": "BR-DISK / CAM Ban",
                "score": -10000,
                "specifications": [
                    {
                        "name": "CAM",
                        "implementation": "ReleaseTitleSpecification",
                        "negate": false,
                        "required": false,
                        "fields": { "value": "\\b(cam|hdcam)\\b" }
                    }
                ]
            }
        ]"#;

        let profile = QualityProfile::from_trash_json("trash-uhd", trash_json).unwrap();
        assert_eq!(profile.name, "trash-uhd");
        assert_eq!(profile.custom_formats.len(), 2);

        let good = evaluate_release(
            "Dune.Part.Two.2024.2160p.UHD.BluRay.REMUX.TrueHD.Atmos-FraMeSToR",
            &profile,
        );
        assert!(good.accepted);
        assert_eq!(good.custom_format_score, 500);

        let bad = evaluate_release("Dune.Part.Two.2024.1080p.HDCAM-GRP", &profile);
        assert!(!bad.accepted);
        assert!(bad.reject_reasons.iter().any(|r| r.contains("banned")));
    }
}
