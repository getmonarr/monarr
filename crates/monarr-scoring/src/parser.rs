use crate::quality::{ArrQuality, Language, QualityModel, Revision};
pub use monarr_core::edition::parse_movie_edition;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::OnceLock;

/// Sonarr release granularity matching `NzbDrone.Core.Parser.Model.ReleaseType`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReleaseType {
    #[default]
    Unknown,
    SingleEpisode,
    MultiEpisode,
    SeasonPack,
    MultiSeasonPack,
}

impl ReleaseType {
    pub fn from_arr_id(id: i32) -> Self {
        match id {
            1 => Self::SingleEpisode,
            2 => Self::MultiEpisode,
            3 => Self::SeasonPack,
            4 => Self::MultiSeasonPack,
            _ => Self::Unknown,
        }
    }

    pub fn to_arr_id(&self) -> i32 {
        match self {
            Self::Unknown => 0,
            Self::SingleEpisode => 1,
            Self::MultiEpisode => 2,
            Self::SeasonPack => 3,
            Self::MultiSeasonPack => 4,
        }
    }

    pub fn parse_arr_str(s: &str) -> Self {
        match s
            .trim()
            .to_ascii_lowercase()
            .replace(['_', '-', ' '], "")
            .as_str()
        {
            "singleepisode" => Self::SingleEpisode,
            "multiepisode" => Self::MultiEpisode,
            "seasonpack" => Self::SeasonPack,
            "multiseasonpack" => Self::MultiSeasonPack,
            _ => Self::Unknown,
        }
    }
}

/// Sonarr-faithful parsed episode information mirroring `ParsedEpisodeInfo`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedEpisodeInfo {
    pub release_title: String,
    pub series_title: String,
    pub clean_series_title: String,
    pub quality: QualityModel,
    pub season_numbers: Vec<i32>,
    pub episode_numbers: Vec<i32>,
    pub absolute_episode_numbers: Vec<i32>,
    pub special_absolute_episode_numbers: Vec<f32>,
    pub air_date: Option<String>,
    pub languages: Vec<Language>,
    pub full_season: bool,
    pub is_partial_season: bool,
    pub is_multi_season: bool,
    pub is_split_episode: bool,
    pub special: bool,
    pub release_group: Option<String>,
    pub release_hash: Option<String>,
    pub season_part: i32,
    pub release_type: ReleaseType,
}

impl ParsedEpisodeInfo {
    /// Keep episode title evidence separate from the series prefix. Only
    /// literal single-episode coordinates qualify, never packs or split parts.
    pub fn single_episode_suffix(&self) -> Option<&str> {
        if self.episode_numbers.len() != 1 || self.is_split_episode {
            return None;
        }
        let token = re_se_single()
            .find(&self.release_title)
            .or_else(|| re_nxnn_multi().find(&self.release_title))?;
        self.release_title.get(token.end()..)
    }

    /// Text following the same multi-episode token used to parse the episode numbers.
    /// This excludes the series prefix so it cannot be mistaken for a story title.
    pub fn multi_episode_suffix(&self) -> Option<&str> {
        if self.episode_numbers.len() < 2 || self.is_split_episode {
            return None;
        }
        let token = re_multi_episode()
            .find(&self.release_title)
            .or_else(|| re_nxnn_multi().find(&self.release_title))?;
        self.release_title.get(token.end()..)
    }

    /// The N in `S01E05.Part.N`. Only the catalog can tell whether this is the
    /// story title or a fragment of the episode. Lettered halves (`E05a`) have none.
    pub fn split_part_number(&self) -> Option<u32> {
        if !self.is_split_episode
            || self.episode_numbers.len() != 1
            || re_se_single()
                .captures(&self.release_title)
                .is_some_and(|c| c.get(3).is_some())
        {
            return None;
        }
        re_split_ep_part()
            .captures(&self.release_title)
            .and_then(|c| c.get(3))
            .and_then(|m| m.as_str().parse().ok())
    }
}

/// Radarr-faithful parsed movie information mirroring `ParsedMovieInfo`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ParsedMovieInfo {
    pub release_title: String,
    pub movie_titles: Vec<String>,
    pub primary_movie_title: String,
    pub clean_title: String,
    pub year: Option<u16>,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<u64>,
    pub quality: QualityModel,
    pub languages: Vec<Language>,
    pub release_group: Option<String>,
    pub release_hash: Option<String>,
    pub edition: Option<String>,
    pub hardcoded_subs: Option<String>,
    pub is_3d: bool,
}

// ---- Compiled Regex Helpers (strictly RE2-safe: zero lookaround) ----

fn re_multi_season() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(])(?:S(\d{1,2})[- ]S(\d{1,2})|S(\d{1,2})-(\d{1,2})|Seasons?[\s._-](\d{1,2})[-–to\s._]+(\d{1,2}))(?:$|[\s._\-\]\)\[])").unwrap()
    })
}

fn re_multi_episode() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        // An optional separator plus an optional E would split E11 into E1 and 1.
        // Only a dash can introduce a second number without its own E.
        Regex::new(r"(?i)(?:^|[\s._\-\[\(])S(\d{1,2})E(\d{1,3})((?:[-_.]?E\d{1,3})+|-(\d{1,3}))([a-d])?(?:$|[\s._\-\]\)\[])").unwrap()
    })
}

fn re_nxnn_multi() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[\s._\-\[\(])(\d{1,2})x(\d{1,3})(?:[-x](\d{1,3}))?(?:$|[\s._\-\]\)\[])",
        )
        .unwrap()
    })
}

fn re_se_single() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?i)(?:^|[\s._\-\[\(])S(\d{1,2}|19\d{2}|20\d{2})[\s._-]*E(\d{1,3})([a-d])?(?:$|[\s._\-\]\)\[])",
        )
        .unwrap()
    })
}

/// `S2 - 05`, `Season 2 - 05`, `2nd Season - 05` and a trailing range such as `S2 - 01-12`. The episode
/// needs two digits, so `Season 1 - 3` stays a season range, as do tight `S01-03`,
/// `Seasons 1 - 3` and two-digit `Season 01 - 03`.
fn re_season_dash_episode() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(])(?:S(\d{1,2})|Season[\s._]*([1-9])|(\d{1,2})(?:st|nd|rd|th)[\s._]+Season)[\s._]+-[\s._]+(\d{2,3})(\.\d)?(?:v\d)?(?:[\s._]*[-~][\s._]*(\d{2,3})(?:v\d)?)?(?:$|[\s._\-\]\)\(\[])").unwrap()
    })
}

/// `Season 3 Episode 5`, `S03 Ep 05`. A plural `Episodes 1-10` does not match.
fn re_season_word_episode() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(])(?:S|Season[\s._-]*)(\d{1,2})[\s._,-]*(?:Episode|Ep|E)[\s._-]*(\d{1,3})(?:-(\d{1,3}))?(?:$|[\s._,\-\]\)\(\[])").unwrap()
    })
}

fn re_split_ep_part() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(])(?:S|Season[\s._-]*)(\d{1,2})[\s._,-]*(?:Episode|Ep|E|-)[\s._-]*(\d{1,3})[\s._-]*(?:Part|Pt)[\s._-]*([1-4])\b").unwrap()
    })
}

fn re_daily_date() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(
            r"(?:^|[\s._\-\[\(])(19\d{2}|20\d{2})[-._\s](\d{2})[-._\s](\d{2})(?:$|[\s._\-\]\)\[])",
        )
        .unwrap()
    })
}

fn re_season_only() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(])(?:S(\d{1,2}|19\d{2}|20\d{2})(?:[\s._-]*(?:Complete|Pack|Part[\s._-]*(\d)))?|Season[\s._-]*(\d{1,2}|19\d{2}|20\d{2})(?:[\s._-]*(?:Complete|Pack|Part[\s._-]*(\d)))?)(?:$|[\s._\-\]\)\[])").unwrap()
    })
}

fn re_anime_range() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\]])-\s*(\d{2,4})\s*-\s*(\d{2,4})(?:v\d)?(?:$|[\s._\-\(\[])")
            .unwrap()
    })
}

fn re_anime_abs() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\]])-\s*(\d{2,4})(?:\.(\d))?(?:v(\d))?(?:$|[\s._\-\(\[])")
            .unwrap()
    })
}

fn re_ep_num() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)E(\d{1,3})").expect("valid episode num regex"))
}

fn re_crc32_hash() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"\[([0-9A-Fa-f]{8})\]").unwrap())
}

fn re_imdb() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\b(tt\d{7,8})\b").unwrap())
}

fn re_tmdb() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)\btmdb(?:id)?[-_:](\d+)\b").unwrap())
}

fn re_leading_group() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^\[([^\[\]]{2,32})\]").unwrap())
}

fn re_trailing_group() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"-([A-Za-z0-9_]{2,28})$").unwrap())
}

fn re_repack_version() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(?:^|[\s._\-\[\(])repack(\d)?(?:$|[\s._\-\]\)\[])").unwrap())
}

fn re_proper() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"(?i)(?:^|[\s._\-\[\(])proper(?:$|[\s._\-\]\)\[])").unwrap())
}

fn re_real() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    // Case-sensitive like upstream: "Real" is an ordinary title word.
    RE.get_or_init(|| Regex::new(r"(?:^|[\s._\-\[\(])REAL(?:$|[\s._\-\]\)\[])").unwrap())
}

fn re_hardcoded_subs() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| {
        Regex::new(r"(?i)(?:^|[\s._\-\[\(])((?:kor|chi|jap|spa|fre|ger)sub(?:s|bed)?|hc|hardcoded|korsub)(?:$|[\s._\-\]\)\[])").unwrap()
    })
}

fn re_hashed_32() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[0-9a-zA-Z]{32}$").unwrap())
}

fn re_hashed_24() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^[a-z0-9]{24}$").unwrap())
}

fn re_hashed_nzbgeek() -> &'static Regex {
    static RE: OnceLock<Regex> = OnceLock::new();
    RE.get_or_init(|| Regex::new(r"^(?:[A-Z]{11}\d{3}|[a-z]{12}\d{3})$").unwrap())
}

/// Checks if a title matches Sonarr/Radarr's `RejectHashedReleasesRegex`.
pub fn is_hashed_or_obfuscated_title(title: &str) -> bool {
    let stem = Path::new(title.trim())
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(title.trim());
    let l = stem.to_ascii_lowercase();
    re_hashed_32().is_match(stem)
        || re_hashed_24().is_match(stem)
        || re_hashed_nzbgeek().is_match(stem)
        || matches!(l.as_str(), "123" | "abc" | "b00bs")
        || l.starts_with("abc-xyz")
        || l.starts_with("abc.xyz")
}

/// Checks whether a path is likely a sample file (mirrors `DetectSample.cs`),
/// avoiding false positives on legitimate >150 MB titles containing "sample".
pub fn is_sample_filename(path: &Path, size_bytes: Option<u64>) -> bool {
    let fname = path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    let parent_is_sample = path
        .parent()
        .and_then(|p| p.file_name())
        .and_then(|s| s.to_str())
        .is_some_and(|s| s.eq_ignore_ascii_case("sample"));
    if parent_is_sample {
        return true;
    }
    let has_sample_token = has_token_str(&fname, "sample") || fname == "etrg";
    if !has_sample_token {
        return false;
    }
    // Any file > 150 MiB is almost certainly a real feature/episode even if named "Sample".
    !matches!(size_bytes, Some(sz) if sz > 150 * 1024 * 1024)
}

/// Returns true iff `needle` appears in `haystack` bounded by non-alphanumeric delimiters.
/// Strictly immune to substring false positives (e.g., `"dvd"` does NOT contain `"dv"`,
/// `"camera"` does NOT contain `"cam"`, `"scam"` does NOT contain `"cam"`).
pub fn has_token(haystack: &str, needle: &str) -> bool {
    let h = haystack.to_ascii_lowercase();
    let n = needle.to_ascii_lowercase();
    has_token_str(&h, &n)
}

fn has_token_str(lower_haystack: &str, lower_needle: &str) -> bool {
    let Some(first) = lower_needle.chars().next() else {
        return false;
    };
    let bytes = lower_haystack.as_bytes();
    let nlen = lower_needle.len();
    let mut start = 0usize;
    while let Some(pos) = lower_haystack[start..].find(lower_needle) {
        let abs_pos = start + pos;
        let end_pos = abs_pos + nlen;
        let left_ok = abs_pos == 0 || !bytes[abs_pos - 1].is_ascii_alphanumeric();
        let right_ok = end_pos == bytes.len() || !bytes[end_pos].is_ascii_alphanumeric();
        if left_ok && right_ok {
            return true;
        }
        // Keep overlapping matches possible without splitting a UTF-8 character.
        start = abs_pos + first.len_utf8();
    }
    false
}

fn has_any_token(lower: &str, needles: &[&str]) -> bool {
    needles.iter().any(|n| has_token_str(lower, n))
}

fn strip_media_extension(raw: &str) -> &str {
    let trimmed = raw.trim();
    let Some((stem, suffix)) = trimmed.rsplit_once('.') else {
        return trimmed;
    };
    let extensions = [
        "mkv", "mp4", "avi", "m4v", "ts", "m2ts", "mov", "wmv", "webm", "flv", "mpg", "mpeg", "iso",
    ];
    if !stem.is_empty()
        && extensions
            .iter()
            .any(|ext| suffix.eq_ignore_ascii_case(ext))
    {
        return stem;
    }
    trimmed
}

/// Parse quality & revision using delimited token rules faithful to `QualityParser.cs`.
pub fn parse_quality(raw_title: &str, is_movie: bool) -> QualityModel {
    let title_no_ext = strip_media_extension(raw_title);
    let lower = title_no_ext.to_ascii_lowercase();

    // Parse Revision first.
    let mut real = 0u32;
    for _ in re_real().find_iter(raw_title) {
        real += 1;
    }
    let mut version = 1u32;
    let mut is_repack = false;
    if let Some(cap) = re_repack_version().captures(raw_title) {
        is_repack = true;
        let n = cap
            .get(1)
            .and_then(|m| m.as_str().parse::<u32>().ok())
            .unwrap_or(1);
        version = 1 + n;
    } else if re_proper().is_match(raw_title) {
        version = 2;
    } else if let Some(cap) = re_anime_abs().captures(raw_title) {
        if let Some(v) = cap.get(3).and_then(|m| m.as_str().parse::<u32>().ok()) {
            version = v.max(1);
        }
    }
    let revision = Revision {
        version,
        real,
        is_repack,
    };

    // Resolution detection (strict token boundaries).
    let res = if has_any_token(&lower, &["2160p", "3840x2160"]) {
        2160
    } else if has_any_token(&lower, &["1080p", "1080i", "1920x1080", "fhd"]) {
        1080
    } else if has_any_token(&lower, &["720p", "1280x720"]) {
        720
    } else if has_any_token(&lower, &["576p", "576i"]) {
        576
    } else if has_any_token(&lower, &["480p", "480i", "848x480", "640x480"]) {
        480
    // "UHD" and "4K" can describe the disc or master, so a pixel count wins.
    } else if has_any_token(&lower, &["4k", "uhd"]) {
        2160
    } else {
        0
    };

    let is_remux = has_any_token(&lower, &["remux", "bdremux"]);
    let is_bluray = has_any_token(
        &lower,
        &[
            "bluray", "blu-ray", "bdrip", "brrip", "bd25", "bd50", "uhdbd", "mbluray",
        ],
    );
    let is_brdisk = has_any_token(
        &lower,
        &[
            "brdisk",
            "br-disk",
            "bdmv",
            "bd-iso",
            "bluray iso",
            "complete bluray",
        ],
    );
    // Tags that are also ordinary words or initials (IT, iP, PLAY, STAN, CR, SHO) prove
    // nothing alone. Beside a web token, that token already decides.
    let is_webdl = has_any_token(
        &lower,
        &[
            "web-dl", "webdl", "web.dl", "web", "amzn", "nf", "dsnp", "atvp", "atv", "hmax",
            "pcok", "pmtp", "hulu", "stz", "shdr", "dscp", "epix", "skst", "roko", "roku", "tubi",
            "funi", "hidi", "brav",
        ],
    ) && !has_any_token(&lower, &["webrip", "web-rip", "web.rip"]);
    let is_webrip = has_any_token(&lower, &["webrip", "web-rip", "web.rip"]);
    let is_hdtv = has_any_token(&lower, &["hdtv", "hd-tv", "ahdtv"]);
    // The container extension is already gone. In a movie name a bare TS means
    // telesync unless the title also describes a broadcast.
    let is_broadcast_ts =
        has_token_str(&lower, "ts") && (!is_movie || is_hdtv || has_token_str(&lower, "1080i"));
    let is_rawhd = (is_broadcast_ts || has_any_token(&lower, &["rawhd", "raw-hd", "mpeg2"]))
        && res >= 1080
        && !has_any_token(&lower, &["hdts", "telesync"]);
    let is_sdtv = has_any_token(&lower, &["sdtv", "pdtv", "dsr", "tvrip", "dvb", "hdtvrip"]);
    let is_dvdr = has_any_token(&lower, &["dvdr", "dvd-r", "dvd5", "dvd9", "ntsc", "pal"]);
    let is_dvdscr = has_any_token(&lower, &["dvdscr", "dvd-scr", "screener", "scr"]);
    let is_regional = has_any_token(&lower, &["regional", "r5"]);
    let is_dvd = has_any_token(&lower, &["dvd", "dvdrip", "dvd-rip"]);
    let is_workprint = has_any_token(&lower, &["workprint", "wp"]);
    let is_cam = has_any_token(&lower, &["cam", "hdcam", "camrip", "hqcam"]);
    let is_telesync = has_any_token(&lower, &["telesync", "hdts", "ts", "pdvd"])
        && !(is_rawhd || is_bluray || is_webdl || is_webrip || is_hdtv);
    let is_telecine = has_any_token(&lower, &["telecine", "hdtc", "tc"]);

    let quality = if is_movie && is_workprint {
        ArrQuality::Workprint
    } else if is_movie && is_cam {
        ArrQuality::Cam
    } else if is_movie && is_telesync {
        ArrQuality::Telesync
    } else if is_movie && is_telecine {
        ArrQuality::Telecine
    } else if is_movie && is_dvdscr {
        ArrQuality::Dvdscr
    } else if is_movie && is_regional {
        ArrQuality::Regional
    } else if is_movie && is_brdisk {
        ArrQuality::BrDisk
    } else if is_remux {
        match res {
            2160 => ArrQuality::Remux2160p,
            _ => ArrQuality::Remux1080p,
        }
    } else if is_bluray {
        match res {
            2160 => ArrQuality::Bluray2160p,
            1080 => ArrQuality::Bluray1080p,
            720 => ArrQuality::Bluray720p,
            576 => ArrQuality::Bluray576p,
            _ => ArrQuality::Bluray480p,
        }
    } else if is_webrip {
        match res {
            2160 => ArrQuality::Webrip2160p,
            1080 => ArrQuality::Webrip1080p,
            720 => ArrQuality::Webrip720p,
            _ => ArrQuality::Webrip480p,
        }
    } else if is_webdl {
        match res {
            2160 => ArrQuality::Webdl2160p,
            1080 => ArrQuality::Webdl1080p,
            720 => ArrQuality::Webdl720p,
            _ => ArrQuality::Webdl480p,
        }
    } else if is_rawhd {
        ArrQuality::RawHd
    } else if is_hdtv {
        match res {
            2160 => ArrQuality::Hdtv2160p,
            1080 => ArrQuality::Hdtv1080p,
            720 => ArrQuality::Hdtv720p,
            _ => ArrQuality::Sdtv,
        }
    } else if is_movie && is_dvdr {
        ArrQuality::Dvdr
    } else if is_dvd {
        ArrQuality::Dvd
    } else if is_sdtv {
        ArrQuality::Sdtv
    } else {
        match res {
            2160 => ArrQuality::Webdl2160p,
            1080 => ArrQuality::Webdl1080p,
            720 => ArrQuality::Webdl720p,
            576 => ArrQuality::Bluray576p,
            480 => ArrQuality::Sdtv,
            _ => ArrQuality::Unknown,
        }
    };

    QualityModel { quality, revision }
}

/// Detect audio/release languages matching `LanguageParser.cs`.
pub fn parse_languages(raw_title: &str) -> Vec<Language> {
    let lower = raw_title.to_ascii_lowercase();
    let mut langs = Vec::new();
    let checks: &[(&[&str], Language)] = &[
        (
            &[
                "multi",
                "multilang",
                "dual-audio",
                "dual.audio",
                "dualaudio",
            ],
            Language::Multi,
        ),
        (
            &[
                "french",
                "truefrench",
                "vff",
                "vfq",
                "vfi",
                "vf2",
                "vostfr",
                "fre",
            ],
            Language::French,
        ),
        (&["german", "deutsch", "ger", "gerdub"], Language::German),
        (&["spanish", "castellano", "esp", "spa"], Language::Spanish),
        (
            &["latino", "lat", "spanish.latino"],
            Language::SpanishLatino,
        ),
        (&["italian", "ita"], Language::Italian),
        (&["japanese", "jap", "jpn"], Language::Japanese),
        (&["korean", "kor"], Language::Korean),
        (
            &["chinese", "mandarin", "cantonese", "chs", "cht"],
            Language::Chinese,
        ),
        (&["russian", "rus"], Language::Russian),
        (&["polish", "pol", "pl"], Language::Polish),
        (&["portuguese", "por"], Language::Portuguese),
        (&["dublado", "pt-br", "ptbr"], Language::PortugueseBrazil),
        (&["hindi", "hin"], Language::Hindi),
        (&["arabic", "ara"], Language::Arabic),
        (&["dutch", "nl", "nld", "flemish"], Language::Dutch),
        (&["swedish", "swe", "swesub"], Language::Swedish),
        (&["norwegian", "nor", "norsub"], Language::Norwegian),
        (&["danish", "dan", "dansub"], Language::Danish),
        (&["finnish", "fin", "finsub"], Language::Finnish),
        (&["turkish", "tur"], Language::Turkish),
        (&["ukrainian", "ukr"], Language::Ukrainian),
        (&["english", "eng"], Language::English),
    ];

    for (tokens, lang) in checks {
        if has_any_token(&lower, tokens) && !langs.contains(lang) {
            langs.push(*lang);
        }
    }
    if has_token_str(&lower, "nordic") {
        for l in [
            Language::Swedish,
            Language::Norwegian,
            Language::Danish,
            Language::Finnish,
        ] {
            if !langs.contains(&l) {
                langs.push(l);
            }
        }
    }
    if langs.is_empty() {
        langs.push(Language::English);
    }
    langs
}

/// Extract release group handling anime `[Group]` prefix and `-Group` suffix while ignoring codecs/containers.
pub fn parse_release_group(raw_title: &str) -> Option<String> {
    let trimmed = raw_title.trim();
    if let Some(cap) = re_leading_group().captures(trimmed) {
        let g = cap.get(1)?.as_str().trim();
        let gl = g.to_ascii_lowercase();
        if !matches!(
            gl.as_str(),
            "1080p" | "720p" | "2160p" | "480p" | "4k" | "x264" | "x265" | "hevc" | "req"
        ) {
            return Some(g.to_string());
        }
    }

    // Strip known container extensions & trailing bracket tags like [REQ] / [TGx]
    let mut base = trimmed;
    for ext in [
        ".mkv", ".mp4", ".avi", ".m4v", ".ts", ".mov", ".wmv", ".iso",
    ] {
        if base.to_ascii_lowercase().ends_with(ext) {
            base = &base[..base.len() - ext.len()];
            break;
        }
    }
    let mut s = base.trim();
    while s.ends_with(']') {
        if let Some(idx) = s.rfind('[') {
            s = s[..idx].trim();
        } else {
            break;
        }
    }

    let cap = re_trailing_group().captures(s)?;
    let grp = cap.get(1)?.as_str();
    let gl = grp.to_ascii_lowercase();
    if matches!(
        gl.as_str(),
        "dl" | "rip"
            | "ray"
            | "hd"
            | "h264"
            | "h265"
            | "x264"
            | "x265"
            | "hevc"
            | "av1"
            | "atmos"
            | "ddp"
            | "dts"
            | "ma"
            | "1080p"
            | "2160p"
            | "720p"
            | "480p"
            | "10bit"
            | "eng"
            | "multi"
            | "complete"
            | "proper"
            | "repack"
    ) || grp.chars().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    Some(grp.to_string())
}

fn clean_series_or_movie_title(raw: &str) -> String {
    raw.replace(['.', '_'], " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .trim_matches(['-', '(', '[', ' '])
        .to_string()
}

pub fn normalize_search_title(title: &str) -> String {
    title
        .to_ascii_lowercase()
        .chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .collect()
}

fn normalize_title_words(title: &str) -> String {
    title
        .to_ascii_lowercase()
        .replace('&', " and ")
        .chars()
        .map(|c| if c.is_ascii_alphanumeric() { c } else { ' ' })
        .collect::<String>()
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
}

/// Canonical boundary-safe title matcher preventing empty-string matches and short
/// substring false positives (e.g. `"Her"` matching `"Hero"`), while handling leading
/// articles (`the`/`a`/`an`), trailing release years, `&` <-> `and`, and alternate titles.
pub fn canonical_title_matches(
    parsed_clean: &str,
    item_title: &str,
    alt_titles: &[String],
) -> bool {
    let p_compact = normalize_search_title(parsed_clean);
    let p_words = normalize_title_words(parsed_clean);
    if p_compact.is_empty() || p_words.is_empty() {
        return false;
    }
    let strip_trailing_year = |s: &str| -> String {
        let mut parts: Vec<&str> = s.split_whitespace().collect();
        if let Some(last) = parts.last() {
            if last.len() == 4 && last.chars().all(|c| c.is_ascii_digit()) && parts.len() > 1 {
                parts.pop();
            }
        }
        parts.join(" ")
    };
    fn strip_article(s: &str) -> &str {
        s.strip_prefix("the ")
            .or_else(|| s.strip_prefix("an "))
            .or_else(|| s.strip_prefix("a "))
            .unwrap_or(s)
    }

    let p_base = strip_trailing_year(&p_words);
    let p_art = strip_article(&p_base);
    let p_base_compact: String = p_base.chars().filter(|c| !c.is_whitespace()).collect();
    let p_art_compact: String = p_art.chars().filter(|c| !c.is_whitespace()).collect();

    let matches_one = |candidate: &str| -> bool {
        let e_compact = normalize_search_title(candidate);
        let e_words = normalize_title_words(candidate);
        if e_compact.is_empty() || e_words.is_empty() {
            return false;
        }
        let e_base = strip_trailing_year(&e_words);
        let e_art = strip_article(&e_base);
        let e_base_compact: String = e_base.chars().filter(|c| !c.is_whitespace()).collect();
        let e_art_compact: String = e_art.chars().filter(|c| !c.is_whitespace()).collect();
        p_compact == e_compact
            || p_base == e_base
            || p_base_compact == e_base_compact
            || (!p_art_compact.is_empty() && p_art_compact == e_art_compact)
    };

    if matches_one(item_title) {
        return true;
    }
    alt_titles.iter().any(|alt| matches_one(alt))
}

fn push_episode_range(episodes: &mut Vec<i32>, first: i32, last: Option<regex::Match<'_>>) {
    let last = last
        .and_then(|m| m.as_str().parse::<i32>().ok())
        .filter(|&end| end > first && end - first <= 100)
        .unwrap_or(first);
    episodes.extend(first..=last);
}

/// The season and episodes that a file name states beyond doubt, to tell that it
/// is some other episode. Also reads the tight scene forms `s16e14720p` and
/// `grp-show-0401-720`, which are too loose for matching a release. None when
/// the name is unclear or states more than one position.
pub fn stated_episodes(name: &str) -> Option<(i32, Vec<i32>)> {
    static ANY: OnceLock<Regex> = OnceLock::new();
    static TIGHT: OnceLock<Regex> = OnceLock::new();
    let any = ANY.get_or_init(|| Regex::new(r"(?i)s\d{1,4}[\s._-]*e\d").unwrap());
    let ratio = has_token(name, "16x9") || has_token(name, "4x3");
    if ratio || any.find_iter(name).count() > 1 {
        return None;
    }
    let info = parse_episode_title(name);
    if let ([season], [_, ..]) = (
        info.season_numbers.as_slice(),
        info.episode_numbers.as_slice(),
    ) {
        return Some((*season, info.episode_numbers));
    }
    let tight = TIGHT.get_or_init(|| {
        Regex::new(
            r"(?i)(?:s(\d{1,2})e(\d{2})(?:480|576|720|1080|2160)[ip]|^[a-z0-9]+-[a-z0-9]+-0([1-9])(\d{2})-(?:480|576|720|1080|2160)[ip]?)(?:$|[\s._-])",
        )
        .unwrap()
    });
    let found = tight.captures(name)?;
    let number = |a, b| found.get(a).or_else(|| found.get(b))?.as_str().parse().ok();
    let (season, episode) = (number(1, 3)?, number(2, 4)?);
    (episode > 0).then(|| (season, vec![episode]))
}

/// Parse TV release title into full Sonarr `ParsedEpisodeInfo`.
pub fn parse_episode_title(raw_title: &str) -> ParsedEpisodeInfo {
    let release_group = parse_release_group(raw_title);
    let release_hash = re_crc32_hash()
        .captures(raw_title)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string());

    let mut season_numbers: Vec<i32> = Vec::new();
    let mut episode_numbers: Vec<i32> = Vec::new();
    let mut absolute_episode_numbers: Vec<i32> = Vec::new();
    let mut special_absolute_episode_numbers: Vec<f32> = Vec::new();
    let mut air_date: Option<String> = None;
    let mut full_season = false;
    let mut is_partial_season = false;
    let mut is_split_episode = false;
    let mut season_part = 0i32;
    let mut title_cut = raw_title.len();

    // A name that calls itself a pack keeps the season reading below.
    let dash_episode = re_season_dash_episode().captures(raw_title).filter(|c| {
        let rest = c.get(0).map_or("", |m| &raw_title[m.end()..]);
        !["complete", "pack", "batch", "episodes", "eps"]
            .iter()
            .any(|word| has_token(rest, word))
    });

    if let Some(cap) = dash_episode {
        if let Some(m) = cap.get(0) {
            title_cut = title_cut.min(m.start());
        }
        if let Some(s) = cap
            .get(1)
            .or_else(|| cap.get(2))
            .or_else(|| cap.get(3))
            .and_then(|x| x.as_str().parse::<i32>().ok())
        {
            season_numbers.push(s);
        }
        if let Some(dec) = cap.get(5) {
            // A recap such as 06.5 is neither episode 6 nor the season.
            if let Ok(val) = format!("{}{}", &cap[4], dec.as_str()).parse::<f32>() {
                special_absolute_episode_numbers.push(val);
            }
        } else if let Ok(first) = cap[4].parse::<i32>() {
            push_episode_range(&mut episode_numbers, first, cap.get(6));
            is_split_episode = re_split_ep_part().is_match(raw_title);
        }
    } else if let Some(cap) = re_multi_season().captures(raw_title) {
        if let Some(m) = cap.get(0) {
            title_cut = title_cut.min(m.start());
        }
        let start_s = cap
            .get(1)
            .or_else(|| cap.get(3))
            .or_else(|| cap.get(5))
            .and_then(|x| x.as_str().parse::<i32>().ok())
            .unwrap_or(1);
        let end_s = cap
            .get(2)
            .or_else(|| cap.get(4))
            .or_else(|| cap.get(6))
            .and_then(|x| x.as_str().parse::<i32>().ok())
            .unwrap_or(start_s);
        for s in start_s..=end_s.min(start_s + 50) {
            season_numbers.push(s);
        }
        full_season = true;
    } else if let Some(cap) = re_multi_episode().captures(raw_title) {
        let matched = if let Some(m) = cap.get(0) {
            title_cut = title_cut.min(m.start());
            m.as_str()
        } else {
            ""
        };
        if let Some(s) = cap.get(1).and_then(|x| x.as_str().parse::<i32>().ok()) {
            season_numbers.push(s);
        }
        // Extract all E## numbers in the matched token
        let es: Vec<i32> = re_ep_num()
            .captures_iter(matched)
            .filter_map(|c| c.get(1)?.as_str().parse::<i32>().ok())
            .collect();
        // Only an internal dash denotes a range. A trailing dash can start a release tag.
        let range_end = match es.as_slice() {
            [_] => cap.get(4).and_then(|x| x.as_str().parse::<i32>().ok()),
            [_, end] if cap[3].starts_with('-') => Some(*end),
            _ => None,
        };
        if let Some(end) = range_end.filter(|&end| end > es[0] && end - es[0] <= 100) {
            episode_numbers.extend(es[0]..=end);
        } else {
            episode_numbers.extend(es);
        }
        is_split_episode = cap.get(5).is_some();
    } else if let Some(cap) = re_se_single().captures(raw_title) {
        if let Some(m) = cap.get(0) {
            title_cut = title_cut.min(m.start());
        }
        if let Some(s) = cap.get(1).and_then(|x| x.as_str().parse::<i32>().ok()) {
            season_numbers.push(s);
        }
        if let Some(e) = cap.get(2).and_then(|x| x.as_str().parse::<i32>().ok()) {
            episode_numbers.push(e);
        }
        if cap.get(3).is_some() || re_split_ep_part().is_match(raw_title) {
            is_split_episode = true;
        }
    } else if let Some(cap) = re_nxnn_multi().captures(raw_title) {
        if let Some(m) = cap.get(0) {
            title_cut = title_cut.min(m.start());
        }
        if let Some(s) = cap.get(1).and_then(|x| x.as_str().parse::<i32>().ok()) {
            season_numbers.push(s);
        }
        if let Some(e1) = cap.get(2).and_then(|x| x.as_str().parse::<i32>().ok()) {
            if let Some(e2) = cap.get(3).and_then(|x| x.as_str().parse::<i32>().ok()) {
                if e2 > e1 && (e2 - e1) <= 100 {
                    for e in e1..=e2 {
                        episode_numbers.push(e);
                    }
                } else if e2 > e1 {
                    episode_numbers.push(e1);
                    episode_numbers.push(e2);
                } else {
                    episode_numbers.push(e1);
                }
            } else {
                episode_numbers.push(e1);
            }
        }
    } else if let Some(cap) = re_season_word_episode().captures(raw_title) {
        if let Some(m) = cap.get(0) {
            title_cut = title_cut.min(m.start());
        }
        if let Ok(s) = cap[1].parse::<i32>() {
            season_numbers.push(s);
        }
        if let Ok(first) = cap[2].parse::<i32>() {
            push_episode_range(&mut episode_numbers, first, cap.get(3));
            is_split_episode = re_split_ep_part().is_match(raw_title);
        }
    } else if let Some(cap) = re_daily_date().captures(raw_title) {
        if let Some(m) = cap.get(0) {
            title_cut = title_cut.min(m.start());
        }
        let y = cap.get(1).map(|x| x.as_str()).unwrap_or("");
        let mo = cap.get(2).map(|x| x.as_str()).unwrap_or("");
        let d = cap.get(3).map(|x| x.as_str()).unwrap_or("");
        if let (Ok(m_num), Ok(d_num)) = (mo.parse::<u32>(), d.parse::<u32>()) {
            if (1..=12).contains(&m_num) && (1..=31).contains(&d_num) {
                air_date = Some(format!("{y}-{mo}-{d}"));
            }
        }
    } else if let Some(cap) = re_season_only().captures(raw_title) {
        if let Some(m) = cap.get(0) {
            title_cut = title_cut.min(m.start());
        }
        if let Some(s) = cap
            .get(1)
            .or_else(|| cap.get(3))
            .and_then(|x| x.as_str().parse::<i32>().ok())
        {
            season_numbers.push(s);
        }
        if let Some(p) = cap
            .get(2)
            .or_else(|| cap.get(4))
            .and_then(|x| x.as_str().parse::<i32>().ok())
        {
            is_partial_season = true;
            season_part = p;
        }
        full_season = !is_partial_season;
    } else if let Some(cap) = re_anime_range().captures(raw_title) {
        if let Some(m) = cap.get(0) {
            title_cut = title_cut.min(m.start());
        }
        let e1 = cap
            .get(1)
            .and_then(|x| x.as_str().parse::<i32>().ok())
            .unwrap_or(1);
        let e2 = cap
            .get(2)
            .and_then(|x| x.as_str().parse::<i32>().ok())
            .unwrap_or(e1);
        for e in e1..=e2.min(e1 + 200) {
            absolute_episode_numbers.push(e);
        }
    } else if let Some(cap) = re_anime_abs().captures(raw_title) {
        let ep_opt = cap.get(1).and_then(|x| x.as_str().parse::<i32>().ok());
        let is_bare_year = ep_opt.is_some_and(|ep| (1900..=2099).contains(&ep))
            && cap.get(2).is_none()
            && cap.get(3).is_none();
        if !is_bare_year {
            if let Some(m) = cap.get(0) {
                title_cut = title_cut.min(m.start());
            }
            if let (Some(whole), Some(dec)) = (cap.get(1), cap.get(2)) {
                if let Ok(val) = format!("{}.{}", whole.as_str(), dec.as_str()).parse::<f32>() {
                    special_absolute_episode_numbers.push(val);
                }
            } else if let Some(ep) = ep_opt.filter(|&ep| ep > 0) {
                absolute_episode_numbers.push(ep);
            }
        }
    }

    let meta_slice = if title_cut < raw_title.len() {
        &raw_title[title_cut..]
    } else {
        raw_title
    };
    let mut quality = parse_quality(meta_slice, false);
    if quality.quality == ArrQuality::Unknown && meta_slice.len() < raw_title.len() {
        let full_q = parse_quality(raw_title, false);
        if full_q.quality != ArrQuality::Unknown {
            quality.quality = full_q.quality;
        }
        if quality.revision == Revision::default() {
            quality.revision = full_q.revision;
        }
    }
    let languages = parse_languages(meta_slice);

    let special = season_numbers.first() == Some(&0)
        || (episode_numbers.len() == 1 && episode_numbers[0] == 0)
        || has_any_token(&meta_slice.to_ascii_lowercase(), &["ova", "oav", "special"]);

    let is_multi_season = season_numbers.len() > 1;
    let release_type = if episode_numbers.len() > 1 || absolute_episode_numbers.len() > 1 {
        ReleaseType::MultiEpisode
    } else if episode_numbers.len() == 1 || absolute_episode_numbers.len() == 1 {
        ReleaseType::SingleEpisode
    } else if full_season {
        if is_multi_season {
            ReleaseType::MultiSeasonPack
        } else {
            ReleaseType::SeasonPack
        }
    } else {
        ReleaseType::Unknown
    };

    let mut raw_series = &raw_title[..title_cut];
    if let Some(cap) = re_leading_group().captures(raw_series.trim()) {
        let end = cap.get(0).map_or(0, |m| m.end());
        raw_series = raw_series.trim()[end..].trim();
    }
    let series_title = clean_series_or_movie_title(raw_series);
    let clean_series_title = normalize_search_title(&series_title);

    ParsedEpisodeInfo {
        release_title: raw_title.to_string(),
        series_title,
        clean_series_title,
        quality,
        season_numbers,
        episode_numbers,
        absolute_episode_numbers,
        special_absolute_episode_numbers,
        air_date,
        languages,
        full_season,
        is_partial_season,
        is_multi_season,
        is_split_episode,
        special,
        release_group,
        release_hash,
        season_part,
        release_type,
    }
}

/// Parse Movie release title into full Radarr `ParsedMovieInfo`.
pub fn parse_movie_title(raw_title: &str) -> ParsedMovieInfo {
    let release_group = parse_release_group(raw_title);
    let release_hash = re_crc32_hash()
        .captures(raw_title)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string());
    let imdb_id = re_imdb()
        .captures(raw_title)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_ascii_lowercase());
    let tmdb_id = re_tmdb()
        .captures(raw_title)
        .and_then(|c| c.get(1))
        .and_then(|m| m.as_str().parse::<u64>().ok());

    let (year, raw_prefix, meta_slice) = monarr_core::edition::movie_metadata(raw_title);
    let mut quality = parse_quality(meta_slice, true);
    if quality.quality == ArrQuality::Unknown
        && year.is_none()
        && meta_slice.len() < raw_title.len()
    {
        let full_q = parse_quality(raw_title, true);
        if full_q.quality != ArrQuality::Unknown {
            quality.quality = full_q.quality;
        }
        if quality.revision == Revision::default() {
            quality.revision = full_q.revision;
        }
    }
    let languages = parse_languages(meta_slice);
    let edition = parse_movie_edition(meta_slice);
    let hardcoded_subs = re_hardcoded_subs()
        .captures(meta_slice)
        .and_then(|c| c.get(1))
        .map(|m| m.as_str().to_string());
    let is_3d = has_any_token(
        &meta_slice.to_ascii_lowercase(),
        &["3d", "hsbs", "htab", "sbs"],
    );

    let clean_base = clean_series_or_movie_title(raw_prefix);
    let mut movie_titles = Vec::new();
    for part in clean_base.split(" AKA ") {
        let p = part.trim();
        if !p.is_empty() {
            movie_titles.push(p.to_string());
        }
    }
    if movie_titles.is_empty() && !clean_base.is_empty() {
        movie_titles.push(clean_base.clone());
    }
    let primary_movie_title = movie_titles.first().cloned().unwrap_or_default();
    let clean_title = normalize_search_title(&primary_movie_title);

    ParsedMovieInfo {
        release_title: raw_title.to_string(),
        movie_titles,
        primary_movie_title,
        clean_title,
        year,
        imdb_id,
        tmdb_id,
        quality,
        languages,
        release_group,
        release_hash,
        edition,
        hardcoded_subs,
        is_3d,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stated_episodes_reads_only_names_that_leave_no_doubt() {
        for (name, season, episodes) in [
            ("snow-simpsonss16e14720p", 16, vec![14]),
            ("grp-examplelouderandprouder-0401-720-web", 4, vec![1]),
            (
                "Example.S00E501.Inside.the.Episode.720p.BluRay",
                0,
                vec![501],
            ),
            ("Example - 4x03 - Name", 4, vec![3]),
            ("Example.S01E02-E04.720p", 1, vec![2, 3, 4]),
        ] {
            assert_eq!(stated_episodes(name), Some((season, episodes)), "{name}");
        }
        for name in [
            "Example",
            "Example.S16.720p",
            "Example.S01E02.S01E03.720p",
            "Example.16x9.Featurette",
            "Example 4x3 Promo",
            "grp-example-1401-720-web",
            "grp-example-0400-720-web",
            "examples16e141080x",
            "Example.2024.05.06.720p",
            "[Group] Example - 14 [720p]",
        ] {
            assert_eq!(stated_episodes(name), None, "{name}");
        }
    }

    #[test]
    fn unicode_titles_preserve_character_boundaries() {
        assert_eq!(strip_media_extension("𐀅"), "𐀅");
        assert_eq!(strip_media_extension("é123"), "é123");
        assert_eq!(strip_media_extension("春.Ts"), "春");
        assert_eq!(strip_media_extension(".mkv"), ".mkv");
        assert!(!has_token("Caféine", "é"));
        assert!(has_token("Caféine é", "é"));
    }

    #[test]
    fn no_false_positives_on_dvd_and_camera() {
        let dvd_q = parse_quality("Adventures.of.Tintin.2011.DVDRip.XviD-GRP", true);
        assert_eq!(dvd_q.quality, ArrQuality::Dvd);

        let camp_q = parse_quality(
            "Scam.1992.Camera.Stories.S01E01.1080p.WEB-DL.H264-GRP",
            false,
        );
        assert_eq!(camp_q.quality, ArrQuality::Webdl1080p);
        assert_ne!(camp_q.quality, ArrQuality::Cam);

        let ts_ext = parse_quality("Show.S01E01.1080p.HDTV.ts", false);
        assert_eq!(ts_ext.quality, ArrQuality::Hdtv1080p);
        assert_ne!(ts_ext.quality, ArrQuality::Telesync);
    }

    #[test]
    fn parses_revisions_properly() {
        let p = parse_quality(
            "Severance.S02E01.PROPER.2160p.WEB-DL.DDP5.1.DV.HEVC-NTb",
            false,
        );
        assert_eq!(p.quality, ArrQuality::Webdl2160p);
        assert_eq!(p.revision.version, 2);
        assert!(!p.revision.is_repack);

        let r2 = parse_quality("Severance.S02E01.REAL.REPACK2.1080p.WEB-DL-NTb", false);
        assert_eq!(r2.quality, ArrQuality::Webdl1080p);
        assert_eq!(r2.revision.real, 1);
        assert_eq!(r2.revision.version, 3);
        assert!(r2.revision.is_repack);
    }

    #[test]
    fn episode_digits_and_release_tags_do_not_create_extra_episodes() {
        for (title, episode) in [
            ("Show.S02E11.mkv", 11),
            ("Show.S01E19.1080p.WEB-DL", 19),
            ("Show.S03E21.720p.H.264-GRP", 21),
            ("Show.S03E126.264.mkv", 126),
            ("Show.S01E02-720.mkv", 2),
        ] {
            let parsed = parse_episode_title(title);
            assert_eq!(parsed.episode_numbers, [episode], "{title}");
            assert_eq!(parsed.release_type, ReleaseType::SingleEpisode, "{title}");
        }
    }

    #[test]
    fn season_dash_and_worded_episodes_are_single_episodes() {
        for (title, season, episode) in [
            ("[SubsPlease] Show S2 - 05 (1080p) [A1B2C3D4].mkv", 2, 5),
            ("[Group] Show S2 - 05v2 [1080p]", 2, 5),
            ("Show S02 - 12 - Story Title.mkv", 2, 12),
            ("[Group] Show Season 2 - 05 [1080p]", 2, 5),
            ("[Group] Show 2nd Season - 05 [1080p]", 2, 5),
            ("[Group] Show 3rd Season - 12v2 (1080p)", 3, 12),
            ("Show Season 3 Episode 5 1080p WEB-DL", 3, 5),
            ("Show.S03.Ep.05.1080p.WEB-DL", 3, 5),
        ] {
            let parsed = parse_episode_title(title);
            assert_eq!(parsed.season_numbers, [season], "{title}");
            assert_eq!(parsed.episode_numbers, [episode], "{title}");
            assert!(!parsed.full_season, "{title}");
            assert_eq!(parsed.release_type, ReleaseType::SingleEpisode, "{title}");
            assert_eq!(parsed.series_title, "Show", "{title}");
        }
        let v2 = parse_episode_title("[Group] Show S2 - 05v2 [1080p]");
        assert_eq!(v2.quality.revision.version, 2);

        let range = parse_episode_title("[Group] Show S2 - 01-12 [1080p]");
        assert_eq!(range.episode_numbers, (1..=12).collect::<Vec<_>>());
        assert_eq!(range.release_type, ReleaseType::MultiEpisode);

        let recap = parse_episode_title("[Group] Show S2 - 06.5 [1080p]");
        assert!(recap.episode_numbers.is_empty() && !recap.full_season);
        assert!(parse_episode_title("Show Season 3 Episode 5 Part 1 1080p").is_split_episode);
    }

    #[test]
    fn season_ranges_and_packs_are_not_read_as_episodes() {
        for (title, seasons) in [
            ("Show.S01-S03.1080p.BluRay-GRP", vec![1, 2, 3]),
            ("Show.S01-03.1080p.BluRay-GRP", vec![1, 2, 3]),
            ("Show Seasons 1-3 1080p", vec![1, 2, 3]),
            ("Show Seasons 1 - 10 1080p", (1..=10).collect()),
            ("Show Season 1-3 1080p", vec![1, 2, 3]),
            ("Show Season 1 - 3 1080p", vec![1, 2, 3]),
            ("Show Season 01 - 03 1080p", vec![1, 2, 3]),
            ("[Group] Show S2 - 01-12 [Batch]", vec![2]),
            ("Show S01 - 1080p BluRay", vec![1]),
            ("Show Season 3 Episodes 1-10 1080p", vec![3]),
        ] {
            let parsed = parse_episode_title(title);
            assert_eq!(parsed.season_numbers, seasons, "{title}");
            assert!(parsed.full_season, "{title}");
            assert!(parsed.episode_numbers.is_empty(), "{title}");
        }
    }

    #[test]
    fn explicit_pixels_beat_uhd_and_4k_labels() {
        for (title, quality) in [
            (
                "Movie.2019.1080p.UHD.BluRay.x264-GRP",
                ArrQuality::Bluray1080p,
            ),
            (
                "Movie.2019.4K.Remastered.1080p.BluRay-GRP",
                ArrQuality::Bluray1080p,
            ),
            (
                "Movie.2019.2160p.UHD.BluRay.x265-GRP",
                ArrQuality::Bluray2160p,
            ),
            ("Movie.2019.UHD.BluRay.x265-GRP", ArrQuality::Bluray2160p),
            ("Movie.2019.4K.WEB-DL-GRP", ArrQuality::Webdl2160p),
        ] {
            assert_eq!(parse_quality(title, true).quality, quality, "{title}");
        }
    }

    #[test]
    fn ordinary_words_are_not_web_service_tags() {
        for title in [
            "Show.S01E01.Let.It.Go.1080p.HDTV.x264-GRP",
            "Show.S01E01.Foul.Play.1080p.HDTV.x264-GRP",
            "Show.S01E01.Stan.1080p.HDTV.x264-GRP",
        ] {
            let parsed = parse_episode_title(title);
            assert_eq!(parsed.quality.quality, ArrQuality::Hdtv1080p, "{title}");
        }
        for title in [
            "Show.S01E01.1080p.STAN.WEB-DL.H.264-GRP",
            "Show.S01E01.1080p.CR.WEB.H.264-GRP",
            "Show.S01E01.1080p.AMZN.H.264-GRP",
        ] {
            let parsed = parse_episode_title(title);
            assert_eq!(parsed.quality.quality, ArrQuality::Webdl1080p, "{title}");
        }
    }

    #[test]
    fn real_revision_is_case_sensitive() {
        let word = parse_episode_title("Show.S01E01.The.Real.Deal.1080p.WEB-DL-GRP");
        assert_eq!(word.quality.revision.real, 0);
        let flag = parse_episode_title("Show.S01E01.REAL.PROPER.1080p.WEB-DL-GRP");
        assert_eq!(flag.quality.revision.real, 1);
    }

    #[test]
    fn bare_ts_is_telesync_for_movies_and_transport_stream_for_broadcasts() {
        for (title, is_movie, quality) in [
            ("Movie.2024.1080p.TS.x264-GRP", true, ArrQuality::Telesync),
            (
                "Movie.2024.1080p.BluRay.x264-GRP.ts",
                true,
                ArrQuality::Bluray1080p,
            ),
            (
                "Movie.2024.1080i.HDTV.MPEG2.TS-GRP",
                true,
                ArrQuality::RawHd,
            ),
            ("Movie.2024.1080i.TS-GRP", true, ArrQuality::RawHd),
            ("Show.S01E01.1080p.TS-GRP", false, ArrQuality::RawHd),
        ] {
            assert_eq!(parse_quality(title, is_movie).quality, quality, "{title}");
        }
    }

    #[test]
    fn split_part_number_needs_a_numbered_part_after_one_episode() {
        for (title, split, part) in [
            ("Show.S01E05.Part.1.1080p.WEB-DL", true, Some(1)),
            ("Show.S01E05a.1080p.WEB-DL", true, None),
            ("Show.S01E05.1080p.WEB-DL", false, None),
            ("Show.S01E05.The.Heist.Part.1.1080p", false, None),
        ] {
            let parsed = parse_episode_title(title);
            assert_eq!(parsed.is_split_episode, split, "{title}");
            assert_eq!(parsed.split_part_number(), part, "{title}");
        }
    }

    #[test]
    fn episode_lists_and_dash_ranges_use_explicit_boundaries() {
        for (title, episodes) in [
            ("Show.S01E02E03.mkv", vec![2, 3]),
            ("Show-S01E02E04-GRP", vec![2, 4]),
            ("Show.S01E02-E04.mkv", vec![2, 3, 4]),
            ("Show.S01E02-04.mkv", vec![2, 3, 4]),
        ] {
            let parsed = parse_episode_title(title);
            assert_eq!(parsed.episode_numbers, episodes, "{title}");
            assert_eq!(parsed.release_type, ReleaseType::MultiEpisode, "{title}");
        }
    }

    #[test]
    fn parses_sonarr_multi_ep_season_daily_and_anime() {
        let multi = parse_episode_title("Severance.S01E01-E03.1080p.WEB-DL-GRP");
        assert_eq!(multi.season_numbers, vec![1]);
        assert_eq!(multi.episode_numbers, vec![1, 2, 3]);
        assert_eq!(multi.release_type, ReleaseType::MultiEpisode);

        let multi_s = parse_episode_title("Severance.S01-S02.2160p.WEB-DL-GRP");
        assert_eq!(multi_s.season_numbers, vec![1, 2]);
        assert!(multi_s.full_season);
        assert!(multi_s.is_multi_season);
        assert_eq!(multi_s.release_type, ReleaseType::MultiSeasonPack);

        let daily = parse_episode_title("The.Daily.Show.2025.03.14.1080p.WEB.h264-GRP");
        assert_eq!(daily.air_date.as_deref(), Some("2025-03-14"));

        let anime = parse_episode_title("[SubsPlease] Frieren - 028v2 (1080p) [A1B2C3D4].mkv");
        assert_eq!(anime.series_title, "Frieren");
        assert_eq!(anime.absolute_episode_numbers, vec![28]);
        assert_eq!(anime.quality.revision.version, 2);
        assert_eq!(anime.release_group.as_deref(), Some("SubsPlease"));
        assert_eq!(anime.release_hash.as_deref(), Some("A1B2C3D4"));
    }

    #[test]
    fn parses_radarr_movie_editions_ids_and_hardcode_subs() {
        let m = parse_movie_title(
            "Dune.Part.Two.2024.{edition-IMAX}.tt15239678.tmdbid-693134.2160p.UHD.BluRay.REMUX.DV.TrueHD.Atmos-FraMeSToR",
        );
        assert_eq!(m.year, Some(2024));
        assert_eq!(m.edition.as_deref(), Some("IMAX"));
        assert_eq!(m.imdb_id.as_deref(), Some("tt15239678"));
        assert_eq!(m.tmdb_id, Some(693134));
        assert_eq!(m.quality.quality, ArrQuality::Remux2160p);
        assert_eq!(m.release_group.as_deref(), Some("FraMeSToR"));

        let hc = parse_movie_title("Oldboy.2003.1080p.WEB-DL.KORSUB.x264-GRP");
        assert_eq!(hc.hardcoded_subs.as_deref(), Some("KORSUB"));
    }

    #[test]
    fn parser_slices_post_title_metadata_and_guards_anime_years() {
        let ep_title_trap =
            parse_episode_title("Submarine.French.Cam.2024.S01E01.1080p.WEB-DL-GRP");
        assert_eq!(ep_title_trap.quality.quality, ArrQuality::Webdl1080p);
        assert_eq!(ep_title_trap.languages, vec![Language::English]);

        let tv_cam_ignored = parse_quality("Show.S01E01.CAM.1080p.WEB-DL-GRP", false);
        assert_eq!(tv_cam_ignored.quality, ArrQuality::Webdl1080p);

        let year_not_anime = parse_episode_title("Show - 2024 [1080p]");
        assert!(year_not_anime.absolute_episode_numbers.is_empty());

        assert!(canonical_title_matches("Her", "Her", &[]));
        assert!(!canonical_title_matches("Her", "Hero", &[]));
        assert!(canonical_title_matches("Office", "The Office", &[]));
        assert!(canonical_title_matches("Show 2022", "Show", &[]));
    }

    #[test]
    fn movie_edition_matches_core_release_edition_and_ignores_pre_year_text() {
        let cases = [
            "The.Unrated.Movie.2022.1080p.WEB-DL-GRP",
            "The.Unrated.Movie.2022.{edition-Director's Cut}.2160p.UHD.BluRay-GRP",
            "The.Extended.Cut.2022.IMAX.1080p.BluRay-GRP",
            "Dune.Part.Two.2024.{edition-IMAX}.2160p.UHD.BluRay.REMUX-FraMeSToR",
            "Blade.Runner.1982.Final.Cut.2160p.BluRay-GRP",
            "NoYearRelease.Director's.Cut.1080p.BluRay-GRP",
        ];

        for title in cases {
            let parsed = parse_movie_title(title);
            assert_eq!(
                monarr_core::edition::normalize_movie_edition(parsed.edition.as_deref()),
                monarr_core::edition::movie_release_edition(title),
                "regression equivalence failed for {title}"
            );
            assert_eq!(
                parse_movie_edition(title),
                monarr_core::edition::parse_movie_edition(title),
                "parse_movie_edition reexport equivalence failed for {title}"
            );
        }

        let explicit = parse_movie_title(
            "The.Unrated.Movie.2022.{edition-Director's Cut}.2160p.UHD.BluRay-GRP",
        );
        assert_eq!(explicit.primary_movie_title, "The Unrated Movie");
        assert_eq!(explicit.year, Some(2022));
        assert_eq!(explicit.edition.as_deref(), Some("Director's Cut"));
    }
}
