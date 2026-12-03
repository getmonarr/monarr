use crate::quality::QualityModel;
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::Value;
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
pub fn clean_filename_segment(
    input: &str,
    replace_illegal: bool,
    colon_mode: ColonReplacementFormat,
    custom_colon: &str,
) -> String {
    let mut s = input.to_string();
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
    truncate_utf8_bytes(&s, 240)
        .trim_end_matches([' ', '.'])
        .to_string()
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
        if !tail.is_empty() && tail.len() <= 5 && tail.chars().all(|c| c.is_ascii_alphanumeric())
        {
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

fn render_template(template: &str, tokens: &HashMap<&str, String>) -> String {
    // Pass 1: normalize Radarr double-brace edition syntax `{{edition-{Edition Tags}}}` cleanly
    let normalized = template.replace("{{edition-{Edition Tags}}}", "{_edition_braced_}");
    let mut out = String::with_capacity(normalized.len() + 32);
    let mut last = 0usize;
    for cap in re_token().captures_iter(&normalized) {
        let m = cap.get(0).unwrap();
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
    if raw.starts_with('[') && raw.ends_with(']') && raw.len() >= 2 {
        return ("[", &raw[1..raw.len() - 1], "]");
    }
    if raw.starts_with('(') && raw.ends_with(')') && raw.len() >= 2 {
        return ("(", &raw[1..raw.len() - 1], ")");
    }
    if let Some(rest) = raw.strip_prefix('-') {
        return ("-", rest.trim_start(), "");
    }
    ("", raw.trim(), "")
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
            Regex::new(r"(?i)S\{season(?::[^}]*)?\}E\{episode(?::[^}]*)?\}")
                .unwrap()
                .replace(raw_template, multi_token.as_str())
                .to_string()
        } else {
            raw_template.clone()
        };
        if ctx.is_anime && ctx.absolute_numbers.len() > 1 {
            let a_first = ctx.absolute_numbers[0];
            let a_last = *ctx.absolute_numbers.last().unwrap_or(&a_first);
            let abs_block = format!("{a_first:03}-{a_last:03}");
            pre_rendered = Regex::new(r"(?i)\{absolute(?::[^}]*)?\}")
                .unwrap()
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
    parent_dir.join(format!("{rendered_name}.{ext}"))
}

/// Build full target library path for a Radarr movie file.
pub fn build_radarr_movie_path(
    library_root: &Path,
    cfg: &RadarrNamingConfig,
    ctx: &RadarrRenameContext,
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
    library_root.join(folder).join(format!("{file_stem}.{ext}"))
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

        let long_seg = clean_filename_segment(
            &"x".repeat(300),
            true,
            ColonReplacementFormat::Smart,
            "",
        );
        assert!(long_seg.len() <= 240);
    }
}
