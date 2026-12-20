use crate::quality::QualityModel;
use monarr_core::mediainfo::MediaInfoSummary;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ColonReplacementFormat {
    Delete,
    Dash,
    SpaceDash,
    SpaceDashSpace,
    #[default]
    Smart,
    Custom,
}

impl ColonReplacementFormat {
    pub fn parse_arr(v: &Value) -> Self {
        if let Some(n) = v.as_u64() {
            return match n {
                0 => Self::Delete,
                1 => Self::Dash,
                2 => Self::SpaceDash,
                3 => Self::SpaceDashSpace,
                4 => Self::Smart,
                5 => Self::Custom,
                _ => Self::Smart,
            };
        }
        match v
            .as_str()
            .unwrap_or("smart")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "delete" => Self::Delete,
            "dash" => Self::Dash,
            "spacedash" | "space_dash" => Self::SpaceDash,
            "spacedashspace" | "space_dash_space" => Self::SpaceDashSpace,
            "custom" => Self::Custom,
            _ => Self::Smart,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MultiEpisodeStyle {
    Extend,
    Duplicate,
    Repeat,
    Scene,
    Range,
    #[default]
    PrefixedRange,
}

impl MultiEpisodeStyle {
    pub fn parse_arr(v: &Value) -> Self {
        if let Some(n) = v.as_u64() {
            return match n {
                0 => Self::Extend,
                1 => Self::Duplicate,
                2 => Self::Repeat,
                3 => Self::Scene,
                4 => Self::Range,
                _ => Self::PrefixedRange,
            };
        }
        match v
            .as_str()
            .unwrap_or("prefixed_range")
            .trim()
            .to_ascii_lowercase()
            .as_str()
        {
            "extend" => Self::Extend,
            "duplicate" => Self::Duplicate,
            "repeat" => Self::Repeat,
            "scene" => Self::Scene,
            "range" => Self::Range,
            _ => Self::PrefixedRange,
        }
    }
}

/// Sonarr v4 `NamingConfig`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SonarrNamingConfig {
    pub rename_episodes: bool,
    pub replace_illegal_characters: bool,
    pub colon_replacement_format: ColonReplacementFormat,
    #[serde(default)]
    pub custom_colon_replacement_format: String,
    pub multi_episode_style: MultiEpisodeStyle,
    pub standard_episode_format: String,
    pub daily_episode_format: String,
    pub anime_episode_format: String,
    pub series_folder_format: String,
    pub season_folder_format: String,
    pub specials_folder_format: String,
}

impl Default for SonarrNamingConfig {
    fn default() -> Self {
        Self {
            rename_episodes: true,
            replace_illegal_characters: true,
            colon_replacement_format: ColonReplacementFormat::Smart,
            custom_colon_replacement_format: String::new(),
            multi_episode_style: MultiEpisodeStyle::PrefixedRange,
            standard_episode_format:
                "{Series Title} - S{season:00}E{episode:00} - {Episode Title} {[Quality Full]}"
                    .into(),
            daily_episode_format: "{Series Title} - {Air-Date} - {Episode Title} {[Quality Full]}"
                .into(),
            anime_episode_format:
                "{Series Title} - S{season:00}E{episode:00} - {Episode Title} {[Quality Full]}"
                    .into(),
            series_folder_format: "{Series Title}".into(),
            season_folder_format: "Season {season:00}".into(),
            specials_folder_format: "Specials".into(),
        }
    }
}

impl SonarrNamingConfig {
    pub fn from_arr_v3_json(val: &Value) -> Option<Self> {
        let obj = val.as_object()?;
        let def = Self::default();
        Some(Self {
            rename_episodes: obj
                .get("renameEpisodes")
                .and_then(Value::as_bool)
                .unwrap_or(def.rename_episodes),
            replace_illegal_characters: obj
                .get("replaceIllegalCharacters")
                .and_then(Value::as_bool)
                .unwrap_or(def.replace_illegal_characters),
            colon_replacement_format: obj
                .get("colonReplacementFormat")
                .map(ColonReplacementFormat::parse_arr)
                .unwrap_or(def.colon_replacement_format),
            custom_colon_replacement_format: obj
                .get("customColonReplacementFormat")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            multi_episode_style: obj
                .get("multiEpisodeStyle")
                .map(MultiEpisodeStyle::parse_arr)
                .unwrap_or(def.multi_episode_style),
            standard_episode_format: obj
                .get("standardEpisodeFormat")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&def.standard_episode_format)
                .to_string(),
            daily_episode_format: obj
                .get("dailyEpisodeFormat")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&def.daily_episode_format)
                .to_string(),
            anime_episode_format: obj
                .get("animeEpisodeFormat")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&def.anime_episode_format)
                .to_string(),
            series_folder_format: obj
                .get("seriesFolderFormat")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&def.series_folder_format)
                .to_string(),
            season_folder_format: obj
                .get("seasonFolderFormat")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&def.season_folder_format)
                .to_string(),
            specials_folder_format: obj
                .get("specialsFolderFormat")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&def.specials_folder_format)
                .to_string(),
        })
    }

    /// Normalize either canonical `snake_case` `SonarrNamingConfig` JSON or ARR v3 `camelCase` JSON.
    pub fn from_canonical_or_arr_json(val: &Value) -> Result<Self, String> {
        if !val.is_object() {
            return Err("Sonarr naming config JSON must be an object".into());
        }
        if let Ok(mut cfg) = serde_json::from_value::<Self>(val.clone()) {
            let def = Self::default();
            if cfg.standard_episode_format.trim().is_empty() {
                cfg.standard_episode_format = def.standard_episode_format;
            }
            if cfg.daily_episode_format.trim().is_empty() {
                cfg.daily_episode_format = def.daily_episode_format;
            }
            if cfg.anime_episode_format.trim().is_empty() {
                cfg.anime_episode_format = def.anime_episode_format;
            }
            if cfg.series_folder_format.trim().is_empty() {
                cfg.series_folder_format = def.series_folder_format;
            }
            if cfg.season_folder_format.trim().is_empty() {
                cfg.season_folder_format = def.season_folder_format;
            }
            if cfg.specials_folder_format.trim().is_empty() {
                cfg.specials_folder_format = def.specials_folder_format;
            }
            return Ok(cfg);
        }
        Self::from_arr_v3_json(val).ok_or_else(|| "invalid Sonarr naming config payload".into())
    }

    /// Apply TRaSH `docs/json/sonarr/naming/sonarr-naming.json` presets onto this naming config.
    pub fn apply_trash_naming(
        &mut self,
        trash_naming: &Value,
        preset: &TrashSonarrNamingPreset,
    ) -> Result<(), String> {
        let obj = trash_naming
            .as_object()
            .ok_or_else(|| "TRaSH Sonarr naming JSON must be an object".to_string())?;
        if let Some(ref series_key) = preset.series {
            if let Some(v) = obj
                .get("series")
                .and_then(|s| s.get(series_key))
                .and_then(Value::as_str)
            {
                self.series_folder_format = v.to_string();
            }
        }
        if let Some(ref season_key) = preset.season {
            if let Some(v) = obj
                .get("season")
                .and_then(|s| s.get(season_key))
                .and_then(Value::as_str)
            {
                self.season_folder_format = v.to_string();
            }
        }
        if let Some(rename) = preset.rename {
            self.rename_episodes = rename;
        }
        if let Some(eps) = obj.get("episodes").and_then(Value::as_object) {
            if let Some(ref std_key) = preset.standard {
                if let Some(v) = eps
                    .get("standard")
                    .and_then(|s| s.get(std_key))
                    .and_then(Value::as_str)
                {
                    self.standard_episode_format = v.to_string();
                }
            }
            if let Some(ref daily_key) = preset.daily {
                if let Some(v) = eps
                    .get("daily")
                    .and_then(|s| s.get(daily_key))
                    .and_then(Value::as_str)
                {
                    self.daily_episode_format = v.to_string();
                }
            }
            if let Some(ref anime_key) = preset.anime {
                if let Some(v) = eps
                    .get("anime")
                    .and_then(|s| s.get(anime_key))
                    .and_then(Value::as_str)
                {
                    self.anime_episode_format = v.to_string();
                }
            }
        }
        Ok(())
    }

    /// Render concrete sample paths for UI preview.
    pub fn preview_sample(&self) -> Value {
        let std_ctx = SonarrRenameContext {
            series_title: "Severance".into(),
            series_year: Some(2022),
            tvdb_id: Some(371980),
            tmdb_id: Some(95396),
            imdb_id: Some("tt11280740".into()),
            season_number: 2,
            episode_numbers: vec![4],
            episode_title: "Woe's Hollow".into(),
            quality: QualityModel {
                quality: crate::quality::ArrQuality::Webdl1080p,
                revision: crate::quality::Revision::default(),
            },
            release_group: Some("NTb".into()),
            custom_formats: vec!["ATVP".into()],
            original_filename: "Severance.S02E04.1080p.ATVP.WEB-DL.DDP5.1.H.264-NTb.mkv".into(),
            ..Default::default()
        };
        let mi = MediaInfoTokens {
            video_codec: "x264".into(),
            video_bit_depth: "8".into(),
            video_dynamic_range: String::new(),
            video_dynamic_range_type: String::new(),
            audio_codec: "EAC3".into(),
            audio_channels: "5.1".into(),
            audio_languages: "EN".into(),
            subtitle_languages: "EN".into(),
            full: "x264 EAC3 5.1 EN".into(),
            simple: "x264 EAC3 5.1".into(),
            video: "x264".into(),
            audio: "EAC3 5.1".into(),
        };
        let daily_ctx = SonarrRenameContext {
            series_title: "The Daily Show".into(),
            series_year: Some(1996),
            season_number: 29,
            episode_numbers: vec![12],
            episode_title: "Sample Guest".into(),
            air_date: Some("2024-03-14".into()),
            is_daily: true,
            quality: QualityModel {
                quality: crate::quality::ArrQuality::Webdl720p,
                revision: crate::quality::Revision::default(),
            },
            release_group: Some("Kitsune".into()),
            original_filename: "The.Daily.Show.2024.03.14.720p.WEB-DL-Kitsune.mkv".into(),
            ..Default::default()
        };
        let anime_ctx = SonarrRenameContext {
            series_title: "Frieren: Beyond Journey's End".into(),
            series_year: Some(2023),
            season_number: 1,
            episode_numbers: vec![28],
            absolute_numbers: vec![28],
            episode_title: "It Would Be Embarrassing When We Met Again".into(),
            is_anime: true,
            quality: QualityModel {
                quality: crate::quality::ArrQuality::Webdl1080p,
                revision: crate::quality::Revision::default(),
            },
            release_group: Some("SubsPlease".into()),
            original_filename: "[SubsPlease] Frieren - 28 (1080p).mkv".into(),
            ..Default::default()
        };
        let standard_path = build_sonarr_episode_path_with_mediainfo(
            Path::new(""),
            self,
            &std_ctx,
            Some(&mi),
            "mkv",
        );
        let daily_path = build_sonarr_episode_path_with_mediainfo(
            Path::new(""),
            self,
            &daily_ctx,
            Some(&mi),
            "mkv",
        );
        let anime_path = build_sonarr_episode_path_with_mediainfo(
            Path::new(""),
            self,
            &anime_ctx,
            Some(&mi),
            "mkv",
        );
        json!({
            "standard": standard_path.to_string_lossy(),
            "daily": daily_path.to_string_lossy(),
            "anime": anime_path.to_string_lossy(),
        })
    }
}

/// Preset selectors for TRaSH `sonarr-naming.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TrashSonarrNamingPreset {
    pub series: Option<String>,
    pub season: Option<String>,
    pub rename: Option<bool>,
    pub standard: Option<String>,
    pub daily: Option<String>,
    pub anime: Option<String>,
}

/// Radarr v5 `NamingConfig`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RadarrNamingConfig {
    pub rename_movies: bool,
    pub replace_illegal_characters: bool,
    pub colon_replacement_format: ColonReplacementFormat,
    #[serde(default)]
    pub custom_colon_replacement_format: String,
    pub movie_folder_format: String,
    pub standard_movie_format: String,
}

impl Default for RadarrNamingConfig {
    fn default() -> Self {
        Self {
            rename_movies: true,
            replace_illegal_characters: true,
            colon_replacement_format: ColonReplacementFormat::Smart,
            custom_colon_replacement_format: String::new(),
            movie_folder_format: "{Movie Title} ({Release Year})".into(),
            standard_movie_format:
                "{Movie Title} ({Release Year}) {{edition-{Edition Tags}}} {[Quality Full]}".into(),
        }
    }
}

impl RadarrNamingConfig {
    pub fn from_arr_v3_json(val: &Value) -> Option<Self> {
        let obj = val.as_object()?;
        let def = Self::default();
        Some(Self {
            rename_movies: obj
                .get("renameMovies")
                .and_then(Value::as_bool)
                .unwrap_or(def.rename_movies),
            replace_illegal_characters: obj
                .get("replaceIllegalCharacters")
                .and_then(Value::as_bool)
                .unwrap_or(def.replace_illegal_characters),
            colon_replacement_format: obj
                .get("colonReplacementFormat")
                .map(ColonReplacementFormat::parse_arr)
                .unwrap_or(def.colon_replacement_format),
            custom_colon_replacement_format: obj
                .get("customColonReplacementFormat")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_string(),
            movie_folder_format: obj
                .get("movieFolderFormat")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&def.movie_folder_format)
                .to_string(),
            standard_movie_format: obj
                .get("standardMovieFormat")
                .and_then(Value::as_str)
                .filter(|s| !s.is_empty())
                .unwrap_or(&def.standard_movie_format)
                .to_string(),
        })
    }

    /// Normalize either canonical `snake_case` `RadarrNamingConfig` JSON or ARR v3 `camelCase` JSON.
    pub fn from_canonical_or_arr_json(val: &Value) -> Result<Self, String> {
        if !val.is_object() {
            return Err("Radarr naming config JSON must be an object".into());
        }
        if let Ok(mut cfg) = serde_json::from_value::<Self>(val.clone()) {
            let def = Self::default();
            if cfg.movie_folder_format.trim().is_empty() {
                cfg.movie_folder_format = def.movie_folder_format;
            }
            if cfg.standard_movie_format.trim().is_empty() {
                cfg.standard_movie_format = def.standard_movie_format;
            }
            return Ok(cfg);
        }
        Self::from_arr_v3_json(val).ok_or_else(|| "invalid Radarr naming config payload".into())
    }

    /// Apply TRaSH `docs/json/radarr/naming/radarr-naming.json` presets onto this naming config.
    pub fn apply_trash_naming(
        &mut self,
        trash_naming: &Value,
        preset: &TrashRadarrNamingPreset,
    ) -> Result<(), String> {
        let obj = trash_naming
            .as_object()
            .ok_or_else(|| "TRaSH Radarr naming JSON must be an object".to_string())?;
        if let Some(ref folder_key) = preset.folder {
            if let Some(v) = obj
                .get("folder")
                .and_then(|f| f.get(folder_key))
                .and_then(Value::as_str)
            {
                self.movie_folder_format = v.to_string();
            }
        }
        if let Some(rename) = preset.rename {
            self.rename_movies = rename;
        }
        if let Some(ref file_key) = preset.standard {
            if let Some(v) = obj
                .get("file")
                .and_then(|f| f.get(file_key))
                .and_then(Value::as_str)
            {
                self.standard_movie_format = v.to_string();
            }
        }
        Ok(())
    }

    /// Render concrete sample movie path for UI preview.
    pub fn preview_sample(&self) -> Value {
        let ctx = RadarrRenameContext {
            movie_title: "Dune: Part Two".into(),
            original_title: Some("Dune: Part Two".into()),
            release_year: Some(2024),
            imdb_id: Some("tt15239678".into()),
            tmdb_id: Some(693134),
            edition: Some("IMAX".into()),
            certification: Some("PG-13".into()),
            collection_title: Some("Dune Collection".into()),
            quality: QualityModel {
                quality: crate::quality::ArrQuality::Remux2160p,
                revision: crate::quality::Revision::default(),
            },
            release_group: Some("FraMeSToR".into()),
            custom_formats: vec!["DV HDR10".into(), "TrueHD ATMOS".into()],
            original_filename:
                "Dune.Part.Two.2024.2160p.UHD.BluRay.REMUX.DV.TrueHD.Atmos-FraMeSToR.mkv".into(),
        };
        let mi = MediaInfoTokens {
            video_codec: "HEVC".into(),
            video_bit_depth: "10".into(),
            video_dynamic_range: "HDR".into(),
            video_dynamic_range_type: "DV HDR10".into(),
            audio_codec: "TrueHD Atmos".into(),
            audio_channels: "7.1".into(),
            audio_languages: "EN".into(),
            subtitle_languages: "EN+ES".into(),
            full: "HEVC DV HDR10 TrueHD Atmos 7.1 EN".into(),
            simple: "HEVC DV HDR10 TrueHD Atmos 7.1".into(),
            video: "HEVC DV HDR10".into(),
            audio: "TrueHD Atmos 7.1".into(),
        };
        let rendered =
            build_radarr_movie_path_with_mediainfo(Path::new(""), self, &ctx, Some(&mi), "mkv");
        json!({
            "movie": rendered.to_string_lossy(),
        })
    }
}

/// Preset selectors for TRaSH `radarr-naming.json`.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
#[serde(default)]
pub struct TrashRadarrNamingPreset {
    pub folder: Option<String>,
    pub rename: Option<bool>,
    pub standard: Option<String>,
}

/// Pre-formatted MediaInfo naming tokens derived from `MediaInfoSummary` for Sonarr/Radarr organizers.
/// Note: `video_dynamic_range` and `video_dynamic_range_type` are empty for SDR content so optional
/// wrappers like `{[MediaInfo VideoDynamicRange]}` collapse cleanly in filenames.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct MediaInfoTokens {
    pub video_codec: String,
    pub video_bit_depth: String,
    pub video_dynamic_range: String,
    pub video_dynamic_range_type: String,
    pub audio_codec: String,
    pub audio_channels: String,
    pub audio_languages: String,
    pub subtitle_languages: String,
    pub full: String,
    pub simple: String,
    pub video: String,
    pub audio: String,
}

impl MediaInfoTokens {
    pub fn from_summary(summary: &MediaInfoSummary) -> Self {
        let video_codec = summary
            .video_codec
            .as_deref()
            .map(normalize_video_codec_token)
            .unwrap_or_default();
        let video_bit_depth = summary
            .video_bit_depth
            .filter(|&d| d > 0)
            .map(|d| d.to_string())
            .unwrap_or_default();
        let video_dynamic_range = match summary.video_dynamic_range.as_deref().map(str::trim) {
            Some(dr) if !dr.is_empty() && !dr.eq_ignore_ascii_case("sdr") => dr.to_uppercase(),
            _ => String::new(),
        };
        let video_dynamic_range_type =
            match summary.video_dynamic_range_type.as_deref().map(str::trim) {
                Some(drt) if !drt.is_empty() && !drt.eq_ignore_ascii_case("sdr") => drt.to_string(),
                _ => String::new(),
            };
        let audio_codec = normalize_audio_codec_token(
            summary.audio_codec.as_deref().unwrap_or_default(),
            summary.audio_atmos,
            summary.audio_dts_x,
        );
        let audio_channels = summary
            .audio_channels
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(ToOwned::to_owned)
            .or_else(|| summary.audio_channels_raw.map(format_channels_raw))
            .unwrap_or_default();
        let audio_languages = format_lang_list(&summary.audio_languages);
        let subtitle_languages = format_lang_list(&summary.subtitle_languages);

        let dr_part = if !video_dynamic_range_type.is_empty() {
            &video_dynamic_range_type
        } else {
            &video_dynamic_range
        };
        let video = [video_codec.as_str(), dr_part.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let audio = [audio_codec.as_str(), audio_channels.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let simple = [video.as_str(), audio.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");
        let full = [video.as_str(), audio.as_str(), audio_languages.as_str()]
            .into_iter()
            .filter(|s| !s.is_empty())
            .collect::<Vec<_>>()
            .join(" ");

        Self {
            video_codec,
            video_bit_depth,
            video_dynamic_range,
            video_dynamic_range_type,
            audio_codec,
            audio_channels,
            audio_languages,
            subtitle_languages,
            full,
            simple,
            video,
            audio,
        }
    }

    pub fn insert_into(&self, tokens: &mut HashMap<&str, String>) {
        tokens.insert("MediaInfo VideoCodec", self.video_codec.clone());
        tokens.insert("MediaInfo VideoBitDepth", self.video_bit_depth.clone());
        tokens.insert(
            "MediaInfo VideoDynamicRange",
            self.video_dynamic_range.clone(),
        );
        tokens.insert(
            "MediaInfo VideoDynamicRangeType",
            self.video_dynamic_range_type.clone(),
        );
        tokens.insert("MediaInfo AudioCodec", self.audio_codec.clone());
        tokens.insert("MediaInfo AudioChannels", self.audio_channels.clone());
        tokens.insert("MediaInfo AudioLanguages", self.audio_languages.clone());
        tokens.insert(
            "MediaInfo SubtitleLanguages",
            self.subtitle_languages.clone(),
        );
        tokens.insert("MediaInfo Full", self.full.clone());
        tokens.insert("MediaInfo Simple", self.simple.clone());
        tokens.insert("MediaInfo Video", self.video.clone());
        tokens.insert("MediaInfo Audio", self.audio.clone());
    }
}

fn normalize_video_codec_token(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "" => String::new(),
        "hevc" | "h265" | "h.265" => "HEVC".to_string(),
        "x265" => "x265".to_string(),
        "h264" | "h.264" | "avc" => "h264".to_string(),
        "x264" => "x264".to_string(),
        "av1" => "AV1".to_string(),
        "vc1" | "vc-1" => "VC1".to_string(),
        "mpeg2video" | "mpeg2" => "MPEG2".to_string(),
        "vp9" => "VP9".to_string(),
        other => other.to_string(),
    }
}

fn normalize_audio_codec_token(raw: &str, atmos: bool, dts_x: bool) -> String {
    let base = match raw.trim().to_ascii_lowercase().as_str() {
        "" => return String::new(),
        "truehd" | "mlp" => "TrueHD",
        "eac3" | "e-ac-3" | "ddp" | "dd+" => "EAC3",
        "ac3" | "ac-3" | "dd" => "AC3",
        "dts" => "DTS",
        "dts-hd ma" | "dtshd" | "dts_hd" => "DTS-HD MA",
        "aac" => "AAC",
        "flac" => "FLAC",
        "opus" => "Opus",
        "pcm" | "lpcm" | "pcm_s16le" | "pcm_s24le" => "PCM",
        "mp3" => "MP3",
        other => return other.to_string(),
    };
    if dts_x && base.starts_with("DTS") {
        "DTS-X".to_string()
    } else if atmos && matches!(base, "TrueHD" | "EAC3") {
        format!("{base} Atmos")
    } else {
        base.to_string()
    }
}

fn format_channels_raw(ch: u32) -> String {
    match ch {
        1 => "1.0".to_string(),
        2 => "2.0".to_string(),
        6 => "5.1".to_string(),
        8 => "7.1".to_string(),
        n => format!("{n}.0"),
    }
}

fn format_lang_list(langs: &[String]) -> String {
    let mut cleaned = Vec::new();
    for l in langs {
        let up = l.trim().to_ascii_uppercase();
        if !up.is_empty() && up != "UND" && !cleaned.contains(&up) {
            cleaned.push(up);
        }
    }
    cleaned.join("+")
}

/// Parameters required to render a Sonarr path via `FileNameBuilder`.
#[derive(Debug, Clone, Default)]
pub struct SonarrRenameContext {
    pub series_title: String,
    pub series_year: Option<u16>,
    pub imdb_id: Option<String>,
    pub tvdb_id: Option<u64>,
    pub tmdb_id: Option<u64>,
    pub season_number: i32,
    pub episode_numbers: Vec<i32>,
    pub absolute_numbers: Vec<i32>,
    pub episode_title: String,
    pub air_date: Option<String>,
    pub is_daily: bool,
    pub is_anime: bool,
    pub flatten_season_folder: bool,
    pub quality: QualityModel,
    pub release_group: Option<String>,
    pub custom_formats: Vec<String>,
    pub original_filename: String,
}

/// Parameters required to render a Radarr path via `FileNameBuilder`.
#[derive(Debug, Clone, Default)]
pub struct RadarrRenameContext {
    pub movie_title: String,
    pub original_title: Option<String>,
    pub release_year: Option<u16>,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<u64>,
    pub edition: Option<String>,
    pub certification: Option<String>,
    pub collection_title: Option<String>,
    pub quality: QualityModel,
    pub release_group: Option<String>,
    pub custom_formats: Vec<String>,
    pub original_filename: String,
}

fn re_token() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // Matches conditional prefix/suffix forms like {[Token]} or {-Token} or { {Token}} or {Token:00}
        Regex::new(r"\{([^{}]*)\}").unwrap()
    })
}

/// Sanitize filename segment according to `ColonReplacementFormat` + OS-illegal character rules.
/// Unconditionally neutralizes path separators (`/`, `\`), control chars (including NUL),
/// and dot-only segments (`.`, `..`) regardless of `replace_illegal`.
pub fn clean_filename_segment(
    input: &str,
    replace_illegal: bool,
    colon_mode: ColonReplacementFormat,
    custom_colon: &str,
) -> String {
    let mut s: String = input
        .chars()
        .filter(|c| !c.is_control())
        .map(|c| match c {
            '/' | '\\' => '_',
            other => other,
        })
        .collect();
    if replace_illegal {
        s = match colon_mode {
            ColonReplacementFormat::Delete => s.replace(':', ""),
            ColonReplacementFormat::Dash => s.replace(':', "-"),
            ColonReplacementFormat::SpaceDash => s.replace(':', " -"),
            ColonReplacementFormat::SpaceDashSpace => s.replace(':', " - "),
            ColonReplacementFormat::Custom => s.replace(':', custom_colon),
            ColonReplacementFormat::Smart => {
                // Upstream Smart: ": " -> " - ", otherwise ":" -> "-"
                s.replace(": ", " - ").replace(':', "-")
            }
        };
        s = s
            .chars()
            .map(|c| match c {
                '/' | '\\' | '*' | '?' | '"' | '<' | '>' | '|' => '_',
                other => other,
            })
            .collect();
    }
    s = s
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .to_string();
    let cleaned = truncate_utf8_bytes(&s, 240)
        .trim_end_matches([' ', '.'])
        .to_string();
    if cleaned.is_empty() || cleaned == "." || cleaned == ".." || cleaned.chars().all(|c| c == '.')
    {
        String::new()
    } else {
        cleaned
    }
}

fn sanitize_extension(ext: &str, default_ext: &str) -> String {
    let cleaned: String = ext
        .trim()
        .trim_start_matches('.')
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect();
    if cleaned.is_empty() {
        default_ext.to_string()
    } else {
        cleaned
    }
}

fn ensure_contained_path(library_root: &Path, candidate: PathBuf, fallback_leaf: &str) -> PathBuf {
    let has_parent_dir = candidate
        .components()
        .any(|c| matches!(c, std::path::Component::ParentDir));
    if !has_parent_dir && candidate.starts_with(library_root) {
        candidate
    } else {
        library_root.join(fallback_leaf)
    }
}

fn truncate_utf8_bytes(s: &str, max_bytes: usize) -> &str {
    if s.len() <= max_bytes {
        return s;
    }
    let mut idx = max_bytes;
    while idx > 0 && !s.is_char_boundary(idx) {
        idx -= 1;
    }
    &s[..idx]
}

fn original_filename_stem(raw: &str, ext: &str) -> String {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return String::new();
    }
    let dot_ext = format!(".{ext}");
    let stripped = if trimmed
        .to_ascii_lowercase()
        .ends_with(&dot_ext.to_ascii_lowercase())
    {
        &trimmed[..trimmed.len() - dot_ext.len()]
    } else if let Some((stem, tail)) = trimmed.rsplit_once('.') {
        if !tail.is_empty() && tail.len() <= 5 && tail.chars().all(|c| c.is_ascii_alphanumeric()) {
            stem
        } else {
            trimmed
        }
    } else {
        trimmed
    };
    stripped.to_string()
}

fn strip_leading_article(title: &str) -> String {
    for art in ["The ", "An ", "A "] {
        if let Some(rest) = title.strip_prefix(art) {
            return format!("{rest}, {}", art.trim());
        }
    }
    title.to_string()
}

fn clean_alpha(title: &str) -> String {
    title
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == ' ' {
                c
            } else {
                ' '
            }
        })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn format_episode_block(season: i32, episodes: &[i32], style: MultiEpisodeStyle) -> String {
    if episodes.is_empty() {
        return format!("S{season:02}E01");
    }
    if episodes.len() == 1 {
        return format!("S{season:02}E{:02}", episodes[0]);
    }
    let first = episodes[0];
    let last = *episodes.last().unwrap_or(&first);
    match style {
        MultiEpisodeStyle::Extend => format!("S{season:02}E{first:02}-{last:02}"),
        MultiEpisodeStyle::Duplicate => format!("S{season:02}E{first:02}-S{season:02}E{last:02}"),
        MultiEpisodeStyle::Repeat => episodes
            .iter()
            .map(|e| format!("S{season:02}E{e:02}"))
            .collect::<String>(),
        MultiEpisodeStyle::Scene => format!("S{season:02}E{first:02}-E{last:02}"),
        MultiEpisodeStyle::Range => format!("S{season:02}E{first:02}-{last:02}"),
        MultiEpisodeStyle::PrefixedRange => format!("S{season:02}E{first:02}-E{last:02}"),
    }
}

fn format_int_padded(val: i32, spec: Option<&str>) -> String {
    let width = spec.map(|s| s.len()).unwrap_or(0).max(1);
    format!("{:0width$}", val.max(0), width = width)
}

fn re_se_template() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)S\{season(?::[^}]*)?\}E\{episode(?::[^}]*)?\}").expect("valid se regex")
    })
}

fn re_absolute_template() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\{absolute(?::[^}]*)?\}").expect("valid absolute regex"))
}

fn re_nested_tag_token() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(\{|\[)(edition|imdb|imdbid|tmdb|tmdbid|tvdb|tvdbid)-\{([^}]+)\}(\}|\])")
            .expect("valid nested tag regex")
    })
}

fn re_split_mediainfo_pair() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\{\[([^}\]]+)\}\{([^{}\]]+)\]\}").expect("valid split mediainfo pair regex")
    })
}

fn re_bracket_token_suffix() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"\{\[([^}\]]+)\]([A-Za-z0-9]+)\}").expect("valid bracket token suffix regex")
    })
}

fn render_template(template: &str, tokens: &HashMap<&str, String>) -> String {
    // Pass 1: normalize Radarr double-brace edition syntax `{{edition-{Edition Tags}}}` cleanly
    // plus TRaSH single-brace `{edition-{Edition Tags}}`, `{imdb-{ImdbId}}`, `{tmdb-{TmdbId}}`,
    // `{tvdb-{TvdbId}}`, `[imdbid-{ImdbId}]`, `[tmdbid-{TmdbId}]`, `[tvdbid-{TvdbId}]`,
    // split bracket pairs `{[AudioCodec}{ AudioChannels]}`, and `{[VideoBitDepth]bit}`.
    let step1 = template.replace("{{edition-{Edition Tags}}}", "{_edition_braced_}");
    let step2 = re_nested_tag_token()
        .replace_all(&step1, |caps: &regex::Captures<'_>| {
            let open = &caps[1];
            let label = &caps[2];
            let key = &caps[3];
            let close = &caps[4];
            if let Some(val) = lookup_token_case_insensitive(tokens, key).filter(|s| !s.is_empty())
            {
                format!("{open}{label}-{val}{close}")
            } else {
                String::new()
            }
        })
        .into_owned();
    let step3 = re_split_mediainfo_pair()
        .replace_all(&step2, |caps: &regex::Captures<'_>| {
            let k1 = caps[1].trim();
            let raw_k2 = &caps[2];
            let sep = if raw_k2.starts_with(char::is_whitespace) {
                " "
            } else {
                ""
            };
            let k2 = raw_k2.trim();
            let v1 = lookup_token_case_insensitive(tokens, k1)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty());
            let v2 = lookup_token_case_insensitive(tokens, k2)
                .map(|s| s.trim())
                .filter(|s| !s.is_empty());
            match (v1, v2) {
                (Some(a), Some(b)) => format!("[{a}{sep}{b}]"),
                (Some(a), None) => format!("[{a}]"),
                (None, Some(b)) => format!("[{b}]"),
                (None, None) => String::new(),
            }
        })
        .into_owned();
    let normalized = re_bracket_token_suffix()
        .replace_all(&step3, |caps: &regex::Captures<'_>| {
            let key = caps[1].trim();
            let suffix = &caps[2];
            if let Some(val) =
                lookup_token_case_insensitive(tokens, key).filter(|s| !s.trim().is_empty())
            {
                format!("[{}{suffix}]", val.trim())
            } else {
                String::new()
            }
        })
        .into_owned();
    let mut out = String::with_capacity(normalized.len() + 32);
    let mut last = 0usize;
    for cap in re_token().captures_iter(&normalized) {
        let Some(m) = cap.get(0) else {
            continue;
        };
        out.push_str(&normalized[last..m.start()]);
        last = m.end();

        let inner = cap.get(1).map(|c| c.as_str()).unwrap_or("");
        if inner == "_edition_braced_" {
            if let Some(ed) = tokens.get("Edition Tags").filter(|s| !s.is_empty()) {
                out.push_str(&format!("{{edition-{ed}}}"));
            }
            continue;
        }

        // Split format specifier (e.g. season:00)
        let (raw_key_part, pad_spec) = match inner.split_once(':') {
            Some((k, fmt)) => (k, Some(fmt)),
            None => (inner, None),
        };

        // Handle optional prefix/suffix separators inside braces, e.g. "[Quality Full]", "-Release Group"
        let (prefix, key_clean, suffix) = split_affixes(raw_key_part);
        let value = if let Some(val) = lookup_token_case_insensitive(tokens, key_clean) {
            if let Some(spec) = pad_spec {
                if let Ok(n) = val.parse::<i32>() {
                    format_int_padded(n, Some(spec))
                } else {
                    val.clone()
                }
            } else {
                val.clone()
            }
        } else {
            String::new()
        };

        if !value.is_empty() {
            out.push_str(prefix);
            out.push_str(&value);
            out.push_str(suffix);
        }
    }
    out.push_str(&normalized[last..]);
    while out.contains("[]") || out.contains("()") {
        out = out.replace("[]", "").replace("()", "");
    }
    let cleaned = out
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim()
        .trim_matches('-')
        .trim()
        .to_string();
    cleaned
        .replace("- -", "-")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

fn split_affixes(raw: &str) -> (&str, &str, &str) {
    let mut s = raw;
    let mut prefix_len = 0usize;
    if let Some(first) = s.chars().next() {
        if matches!(first, '[' | '(' | '-' | ' ') {
            prefix_len = first.len_utf8();
            s = &s[prefix_len..];
        }
    }
    let prefix = &raw[..prefix_len];
    if prefix == "[" {
        if let Some(close_idx) = s.find(']') {
            let key = s[..close_idx].trim();
            let suffix = &raw[prefix_len + close_idx..];
            return (prefix, key, suffix);
        }
    }
    if prefix == "(" {
        if let Some(close_idx) = s.find(')') {
            let key = s[..close_idx].trim();
            let suffix = &raw[prefix_len + close_idx..];
            return (prefix, key, suffix);
        }
    }
    if let Some(last) = s.chars().next_back() {
        if matches!(last, ']' | ')') {
            let suffix_len = last.len_utf8();
            let key = s[..s.len() - suffix_len].trim();
            let suffix = &raw[raw.len() - suffix_len..];
            return (prefix, key, suffix);
        }
    }
    (prefix, s.trim(), "")
}

fn lookup_token_case_insensitive<'a>(
    tokens: &'a HashMap<&str, String>,
    key: &str,
) -> Option<&'a String> {
    if let Some(v) = tokens.get(key) {
        return Some(v);
    }
    let key_l = key.to_ascii_lowercase();
    for (k, v) in tokens {
        if k.to_ascii_lowercase() == key_l {
            return Some(v);
        }
    }
    None
}

/// Build full target library path for a Sonarr episode file.
pub fn build_sonarr_episode_path(
    library_root: &Path,
    cfg: &SonarrNamingConfig,
    ctx: &SonarrRenameContext,
    ext: &str,
) -> PathBuf {
    build_sonarr_episode_path_with_mediainfo(library_root, cfg, ctx, None, ext)
}

/// Build full target library path for a Sonarr episode file with optional `MediaInfoTokens`.
pub fn build_sonarr_episode_path_with_mediainfo(
    library_root: &Path,
    cfg: &SonarrNamingConfig,
    ctx: &SonarrRenameContext,
    mediainfo: Option<&MediaInfoTokens>,
    ext: &str,
) -> PathBuf {
    let mut tokens: HashMap<&str, String> = HashMap::new();
    let series_clean = clean_alpha(&ctx.series_title);
    let series_the = strip_leading_article(&ctx.series_title);
    let year_s = ctx.series_year.map(|y| y.to_string()).unwrap_or_default();
    let quality_proper = if ctx.quality.revision.version > 1 {
        if ctx.quality.revision.is_repack {
            "Repack"
        } else {
            "Proper"
        }
    } else {
        ""
    };
    let quality_real = if ctx.quality.revision.real > 0 {
        "REAL"
    } else {
        ""
    };
    let quality_full = [
        Some(ctx.quality.quality.title().to_string()),
        (!quality_proper.is_empty()).then(|| quality_proper.to_string()),
        (!quality_real.is_empty()).then(|| quality_real.to_string()),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ");

    let first_ep = ctx.episode_numbers.first().copied().unwrap_or(1);
    let first_abs = ctx.absolute_numbers.first().copied().unwrap_or(first_ep);
    let ep_clean = clean_alpha(&ctx.episode_title);

    tokens.insert("Series Title", ctx.series_title.clone());
    tokens.insert("Series CleanTitle", series_clean.clone());
    tokens.insert("Series TitleThe", series_the);
    tokens.insert(
        "Series TitleYear",
        if year_s.is_empty() {
            ctx.series_title.clone()
        } else {
            format!("{} ({year_s})", ctx.series_title)
        },
    );
    tokens.insert("Series Year", year_s);
    tokens.insert("ImdbId", ctx.imdb_id.clone().unwrap_or_default());
    tokens.insert(
        "TvdbId",
        ctx.tvdb_id.map(|id| id.to_string()).unwrap_or_default(),
    );
    tokens.insert(
        "TmdbId",
        ctx.tmdb_id.map(|id| id.to_string()).unwrap_or_default(),
    );
    tokens.insert("season", ctx.season_number.to_string());
    tokens.insert("Season", ctx.season_number.to_string());
    tokens.insert("episode", first_ep.to_string());
    tokens.insert("Episode", first_ep.to_string());
    tokens.insert("absolute", first_abs.to_string());
    tokens.insert("Episode Title", ctx.episode_title.clone());
    tokens.insert("Episode CleanTitle", ep_clean);
    tokens.insert(
        "Air-Date",
        ctx.air_date.clone().unwrap_or_else(|| "Unknown".into()),
    );
    tokens.insert(
        "Air Date",
        ctx.air_date.clone().unwrap_or_else(|| "Unknown".into()),
    );
    tokens.insert("Quality Title", ctx.quality.quality.title().to_string());
    tokens.insert("Quality Full", quality_full);
    tokens.insert("Quality Proper", quality_proper.to_string());
    tokens.insert("Quality Real", quality_real.to_string());
    tokens.insert(
        "Release Group",
        ctx.release_group.clone().unwrap_or_default(),
    );
    tokens.insert("Custom Formats", ctx.custom_formats.join(" "));
    tokens.insert("Original Filename", ctx.original_filename.clone());
    if let Some(mi) = mediainfo {
        mi.insert_into(&mut tokens);
    }

    let series_folder = clean_filename_segment(
        &render_template(&cfg.series_folder_format, &tokens),
        cfg.replace_illegal_characters,
        cfg.colon_replacement_format,
        &cfg.custom_colon_replacement_format,
    );

    let season_folder = if ctx.flatten_season_folder || cfg.season_folder_format.trim().is_empty() {
        String::new()
    } else if ctx.season_number == 0 {
        clean_filename_segment(
            &cfg.specials_folder_format,
            cfg.replace_illegal_characters,
            cfg.colon_replacement_format,
            &cfg.custom_colon_replacement_format,
        )
    } else {
        clean_filename_segment(
            &render_template(&cfg.season_folder_format, &tokens),
            cfg.replace_illegal_characters,
            cfg.colon_replacement_format,
            &cfg.custom_colon_replacement_format,
        )
    };

    let rendered_name = if !cfg.rename_episodes && !ctx.original_filename.trim().is_empty() {
        clean_filename_segment(
            &original_filename_stem(&ctx.original_filename, ext),
            cfg.replace_illegal_characters,
            cfg.colon_replacement_format,
            &cfg.custom_colon_replacement_format,
        )
    } else {
        let raw_template = if ctx.is_daily {
            &cfg.daily_episode_format
        } else if ctx.is_anime {
            &cfg.anime_episode_format
        } else {
            &cfg.standard_episode_format
        };

        // Expand multi-episode pattern if >1 episode
        let multi_token = format_episode_block(
            ctx.season_number,
            &ctx.episode_numbers,
            cfg.multi_episode_style,
        );
        let mut pre_rendered = if ctx.episode_numbers.len() > 1 {
            re_se_template()
                .replace(raw_template, multi_token.as_str())
                .to_string()
        } else {
            raw_template.clone()
        };
        if ctx.is_anime && ctx.absolute_numbers.len() > 1 {
            let a_first = ctx.absolute_numbers[0];
            let a_last = *ctx.absolute_numbers.last().unwrap_or(&a_first);
            let abs_block = format!("{a_first:03}-{a_last:03}");
            pre_rendered = re_absolute_template()
                .replace(&pre_rendered, abs_block.as_str())
                .to_string();
        }

        clean_filename_segment(
            &render_template(&pre_rendered, &tokens),
            cfg.replace_illegal_characters,
            cfg.colon_replacement_format,
            &cfg.custom_colon_replacement_format,
        )
    };
    let safe_ext = sanitize_extension(ext, "mkv");
    let fallback_stem = clean_filename_segment(
        &original_filename_stem(&ctx.original_filename, ext),
        cfg.replace_illegal_characters,
        cfg.colon_replacement_format,
        &cfg.custom_colon_replacement_format,
    );
    let safe_name = if !rendered_name.is_empty() {
        rendered_name.as_str()
    } else if !fallback_stem.is_empty() {
        fallback_stem.as_str()
    } else {
        "Unknown"
    };
    let leaf = format!("{safe_name}.{safe_ext}");
    let series_dir = if series_folder.is_empty() {
        library_root.to_path_buf()
    } else {
        library_root.join(series_folder)
    };
    let parent_dir = if season_folder.is_empty() {
        series_dir
    } else {
        series_dir.join(season_folder)
    };
    ensure_contained_path(library_root, parent_dir.join(&leaf), &leaf)
}

/// Build full target library path for a Radarr movie file.
pub fn build_radarr_movie_path(
    library_root: &Path,
    cfg: &RadarrNamingConfig,
    ctx: &RadarrRenameContext,
    ext: &str,
) -> PathBuf {
    build_radarr_movie_path_with_mediainfo(library_root, cfg, ctx, None, ext)
}

/// Build full target library path for a Radarr movie file with optional `MediaInfoTokens`.
pub fn build_radarr_movie_path_with_mediainfo(
    library_root: &Path,
    cfg: &RadarrNamingConfig,
    ctx: &RadarrRenameContext,
    mediainfo: Option<&MediaInfoTokens>,
    ext: &str,
) -> PathBuf {
    let mut tokens: HashMap<&str, String> = HashMap::new();
    let movie_clean = clean_alpha(&ctx.movie_title);
    let year_s = ctx.release_year.map(|y| y.to_string()).unwrap_or_default();
    let quality_proper = if ctx.quality.revision.version > 1 {
        if ctx.quality.revision.is_repack {
            "Repack"
        } else {
            "Proper"
        }
    } else {
        ""
    };
    let quality_real = if ctx.quality.revision.real > 0 {
        "REAL"
    } else {
        ""
    };
    let quality_full = [
        Some(ctx.quality.quality.title().to_string()),
        (!quality_proper.is_empty()).then(|| quality_proper.to_string()),
        (!quality_real.is_empty()).then(|| quality_real.to_string()),
    ]
    .into_iter()
    .flatten()
    .collect::<Vec<_>>()
    .join(" ");

    tokens.insert("Movie Title", ctx.movie_title.clone());
    tokens.insert("Movie CleanTitle", movie_clean);
    tokens.insert("Movie TitleThe", strip_leading_article(&ctx.movie_title));
    tokens.insert(
        "Movie OriginalTitle",
        ctx.original_title
            .clone()
            .unwrap_or_else(|| ctx.movie_title.clone()),
    );
    tokens.insert("Release Year", year_s);
    tokens.insert("Edition Tags", ctx.edition.clone().unwrap_or_default());
    tokens.insert(
        "Movie Certification",
        ctx.certification.clone().unwrap_or_default(),
    );
    tokens.insert(
        "Movie Collection",
        ctx.collection_title.clone().unwrap_or_default(),
    );
    tokens.insert("ImdbId", ctx.imdb_id.clone().unwrap_or_default());
    tokens.insert(
        "TmdbId",
        ctx.tmdb_id.map(|id| id.to_string()).unwrap_or_default(),
    );
    tokens.insert("Quality Title", ctx.quality.quality.title().to_string());
    tokens.insert("Quality Full", quality_full);
    tokens.insert("Quality Proper", quality_proper.to_string());
    tokens.insert("Quality Real", quality_real.to_string());
    tokens.insert(
        "Release Group",
        ctx.release_group.clone().unwrap_or_default(),
    );
    tokens.insert("Custom Formats", ctx.custom_formats.join(" "));
    tokens.insert("Original Filename", ctx.original_filename.clone());
    if let Some(mi) = mediainfo {
        mi.insert_into(&mut tokens);
    }

    let folder = clean_filename_segment(
        &render_template(&cfg.movie_folder_format, &tokens),
        cfg.replace_illegal_characters,
        cfg.colon_replacement_format,
        &cfg.custom_colon_replacement_format,
    );
    let file_stem = if !cfg.rename_movies && !ctx.original_filename.trim().is_empty() {
        clean_filename_segment(
            &original_filename_stem(&ctx.original_filename, ext),
            cfg.replace_illegal_characters,
            cfg.colon_replacement_format,
            &cfg.custom_colon_replacement_format,
        )
    } else {
        clean_filename_segment(
            &render_template(&cfg.standard_movie_format, &tokens),
            cfg.replace_illegal_characters,
            cfg.colon_replacement_format,
            &cfg.custom_colon_replacement_format,
        )
    };
    let safe_ext = sanitize_extension(ext, "mkv");
    let fallback_stem = clean_filename_segment(
        &original_filename_stem(&ctx.original_filename, ext),
        cfg.replace_illegal_characters,
        cfg.colon_replacement_format,
        &cfg.custom_colon_replacement_format,
    );
    let safe_stem = if !file_stem.is_empty() {
        file_stem.as_str()
    } else if !fallback_stem.is_empty() {
        fallback_stem.as_str()
    } else {
        "Unknown"
    };
    let leaf = format!("{safe_stem}.{safe_ext}");
    let parent = if folder.is_empty() {
        library_root.to_path_buf()
    } else {
        library_root.join(folder)
    };
    ensure_contained_path(library_root, parent.join(&leaf), &leaf)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::quality::{ArrQuality, Revision};

    #[test]
    fn radarr_organizer_collapses_missing_edition_and_formats_present_edition() {
        let cfg = RadarrNamingConfig::default();
        let p_no_ed = build_radarr_movie_path(
            Path::new("/movies"),
            &cfg,
            &RadarrRenameContext {
                movie_title: "Mission: Impossible - Fallout".into(),
                release_year: Some(2018),
                quality: QualityModel {
                    quality: ArrQuality::Remux2160p,
                    revision: Revision::default(),
                },
                ..Default::default()
            },
            "mkv",
        );
        assert_eq!(
            p_no_ed,
            PathBuf::from(
                "/movies/Mission - Impossible - Fallout (2018)/Mission - Impossible - Fallout (2018) [Remux-2160p].mkv"
            )
        );

        let p_ed = build_radarr_movie_path(
            Path::new("/movies"),
            &cfg,
            &RadarrRenameContext {
                movie_title: "Blade Runner 2049".into(),
                release_year: Some(2017),
                edition: Some("IMAX".into()),
                quality: QualityModel {
                    quality: ArrQuality::Remux2160p,
                    revision: Revision::default(),
                },
                ..Default::default()
            },
            "mkv",
        );
        assert_eq!(
            p_ed,
            PathBuf::from(
                "/movies/Blade Runner 2049 (2017)/Blade Runner 2049 (2017) {edition-IMAX} [Remux-2160p].mkv"
            )
        );
    }

    #[test]
    fn sonarr_organizer_handles_multi_episode_and_specials() {
        let cfg = SonarrNamingConfig::default();
        let multi = build_sonarr_episode_path(
            Path::new("/tv"),
            &cfg,
            &SonarrRenameContext {
                series_title: "Severance".into(),
                season_number: 1,
                episode_numbers: vec![1, 2],
                episode_title: "Good News About Hell".into(),
                quality: QualityModel {
                    quality: ArrQuality::Webdl1080p,
                    revision: Revision {
                        version: 2,
                        real: 0,
                        is_repack: false,
                    },
                },
                ..Default::default()
            },
            "mkv",
        );
        assert_eq!(
            multi,
            PathBuf::from(
                "/tv/Severance/Season 01/Severance - S01E01-E02 - Good News About Hell [WEBDL-1080p Proper].mkv"
            )
        );

        let special = build_sonarr_episode_path(
            Path::new("/tv"),
            &cfg,
            &SonarrRenameContext {
                series_title: "Severance".into(),
                season_number: 0,
                episode_numbers: vec![1],
                episode_title: "Pilot Cut".into(),
                quality: QualityModel {
                    quality: ArrQuality::Webdl720p,
                    revision: Revision::default(),
                },
                ..Default::default()
            },
            "mkv",
        );
        assert_eq!(
            special,
            PathBuf::from("/tv/Severance/Specials/Severance - S00E01 - Pilot Cut [WEBDL-720p].mkv")
        );

        let no_rename_cfg = SonarrNamingConfig {
            rename_episodes: false,
            ..Default::default()
        };
        let keep_orig = build_sonarr_episode_path(
            Path::new("/tv"),
            &no_rename_cfg,
            &SonarrRenameContext {
                series_title: "Severance".into(),
                season_number: 1,
                flatten_season_folder: true,
                original_filename: "Severance.S01E01.1080p.WEB-DL-GRP.mkv".into(),
                ..Default::default()
            },
            "mkv",
        );
        assert_eq!(
            keep_orig,
            PathBuf::from("/tv/Severance/Severance.S01E01.1080p.WEB-DL-GRP.mkv")
        );

        let long_seg =
            clean_filename_segment(&"x".repeat(300), true, ColonReplacementFormat::Smart, "");
        assert!(long_seg.len() <= 240);
    }

    #[test]
    fn mediainfo_tokens_and_trash_naming_render_cleanly() {
        let mut radarr_cfg = RadarrNamingConfig::default();
        let trash_radarr = json!({
            "folder": {
                "plex-tmdb": "{Movie CleanTitle} ({Release Year}) {tmdb-{TmdbId}}"
            },
            "file": {
                "plex-tmdb": "{Movie CleanTitle} ({Release Year}) {tmdb-{TmdbId}} {[Custom Formats]}{[Quality Full]}{[MediaInfo VideoDynamicRange]}{[MediaInfo VideoCodec]}{[MediaInfo AudioCodec}{ MediaInfo AudioChannels]}{[MediaInfo SubtitleLanguages]}{-Release Group}"
            }
        });
        radarr_cfg
            .apply_trash_naming(
                &trash_radarr,
                &TrashRadarrNamingPreset {
                    folder: Some("plex-tmdb".into()),
                    rename: Some(true),
                    standard: Some("plex-tmdb".into()),
                },
            )
            .unwrap();

        let summary = MediaInfoSummary {
            video_codec: Some("hevc".into()),
            video_bit_depth: Some(10),
            video_dynamic_range: Some("HDR".into()),
            video_dynamic_range_type: Some("DV HDR10".into()),
            audio_codec: Some("truehd".into()),
            audio_channels: Some("7.1".into()),
            audio_atmos: true,
            audio_languages: vec!["eng".into()],
            subtitle_languages: vec!["eng".into(), "spa".into()],
            ..Default::default()
        };
        let mi = MediaInfoTokens::from_summary(&summary);
        assert_eq!(mi.video_codec, "HEVC");
        assert_eq!(mi.audio_codec, "TrueHD Atmos");
        assert_eq!(mi.audio_channels, "7.1");
        assert_eq!(mi.video_dynamic_range, "HDR");
        assert_eq!(mi.subtitle_languages, "ENG+SPA");

        let cfs = vec![
            crate::custom_formats::CustomFormat {
                id: "cf:1".into(),
                name: "DV".into(),
                include_when_renaming: true,
                specifications: vec![],
                default_score: None,
            },
            crate::custom_formats::CustomFormat {
                id: "cf:2".into(),
                name: "HiddenCF".into(),
                include_when_renaming: false,
                specifications: vec![],
                default_score: None,
            },
        ];
        let rename_cfs = crate::custom_formats::custom_format_names_for_renaming(&cfs);
        assert_eq!(rename_cfs, vec!["DV".to_string()]);

        let rendered = build_radarr_movie_path_with_mediainfo(
            Path::new("/movies"),
            &radarr_cfg,
            &RadarrRenameContext {
                movie_title: "Dune: Part Two".into(),
                release_year: Some(2024),
                tmdb_id: Some(693134),
                quality: QualityModel {
                    quality: ArrQuality::Remux2160p,
                    revision: Revision::default(),
                },
                release_group: Some("FraMeSToR".into()),
                custom_formats: rename_cfs,
                ..Default::default()
            },
            Some(&mi),
            "mkv",
        );
        let s = rendered.to_string_lossy();
        assert!(s.contains("[DV]"));
        assert!(!s.contains("HiddenCF"));
        assert!(s.contains("[HDR]"));
        assert!(s.contains("[HEVC]"));
        assert!(s.contains("[TrueHD Atmos 7.1]"));
        assert!(s.contains("[ENG+SPA]"));
        assert!(s.ends_with("-FraMeSToR.mkv"));

        // SDR collapses optional {[MediaInfo VideoDynamicRange]} cleanly
        let sdr_mi = MediaInfoTokens::from_summary(&MediaInfoSummary {
            video_codec: Some("h264".into()),
            video_dynamic_range: Some("SDR".into()),
            audio_codec: Some("eac3".into()),
            audio_channels: Some("5.1".into()),
            ..Default::default()
        });
        assert_eq!(sdr_mi.video_dynamic_range, "");
        let sdr_rendered = build_radarr_movie_path_with_mediainfo(
            Path::new("/movies"),
            &radarr_cfg,
            &RadarrRenameContext {
                movie_title: "Arrival".into(),
                release_year: Some(2016),
                tmdb_id: Some(329865),
                quality: QualityModel {
                    quality: ArrQuality::Webdl1080p,
                    revision: Revision::default(),
                },
                ..Default::default()
            },
            Some(&sdr_mi),
            "mkv",
        );
        assert!(!sdr_rendered.to_string_lossy().contains("SDR"));
        assert!(!sdr_rendered.to_string_lossy().contains("[]"));

        let camel_sonarr = SonarrNamingConfig::from_canonical_or_arr_json(&json!({
            "renameEpisodes": true,
            "colonReplacementFormat": "smart",
            "seriesFolderFormat": "{Series Title}",
            "seasonFolderFormat": "Season {season:00}"
        }))
        .unwrap();
        assert!(camel_sonarr.preview_sample()["standard"]
            .as_str()
            .unwrap()
            .contains("Severance"));
    }

    #[test]
    fn as05_organizer_prevents_traversal_even_when_replace_illegal_is_false() {
        let cfg = RadarrNamingConfig {
            rename_movies: true,
            replace_illegal_characters: false,
            ..Default::default()
        };
        for evil in ["/tmp/pwn", "../../etc/passwd", "..", "a\0b\nc"] {
            let planned = build_radarr_movie_path(
                Path::new("/movies"),
                &cfg,
                &RadarrRenameContext {
                    movie_title: evil.into(),
                    quality: QualityModel {
                        quality: ArrQuality::Webdl1080p,
                        revision: Revision::default(),
                    },
                    ..Default::default()
                },
                "../../sh",
            );
            assert!(
                planned.starts_with(Path::new("/movies")),
                "escaped root for {evil:?}: {planned:?}"
            );
            assert!(
                !planned
                    .components()
                    .any(|c| matches!(c, std::path::Component::ParentDir)),
                "ParentDir found for {evil:?}: {planned:?}"
            );
            assert!(!planned.to_string_lossy().chars().any(char::is_control));
        }

        let scfg = SonarrNamingConfig {
            rename_episodes: true,
            replace_illegal_characters: false,
            ..Default::default()
        };
        let sp = build_sonarr_episode_path(
            Path::new("/tv"),
            &scfg,
            &SonarrRenameContext {
                series_title: "/etc/cron.d/evil".into(),
                episode_title: "../../escape".into(),
                season_number: 1,
                episode_numbers: vec![1],
                quality: QualityModel {
                    quality: ArrQuality::Webdl1080p,
                    revision: Revision::default(),
                },
                ..Default::default()
            },
            "mkv",
        );
        assert!(sp.starts_with(Path::new("/tv")), "got {sp:?}");
        assert!(!sp
            .components()
            .any(|c| matches!(c, std::path::Component::ParentDir)));
    }
}
