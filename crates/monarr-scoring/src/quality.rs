use serde::{Deserialize, Serialize};
use std::cmp::Ordering;

/// Quality source matching Sonarr v4 / Radarr v5 `QualitySource`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualitySource {
    Unknown,
    Television,
    TelevisionRaw,
    Web,
    WebRip,
    Dvd,
    Bluray,
    BlurayRaw,
    Workprint,
    Cam,
    Telesync,
    Telecine,
}

impl QualitySource {
    pub fn parse_arr_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "television" | "tv" => Self::Television,
            "televisionraw" | "television_raw" => Self::TelevisionRaw,
            "web" | "webdl" => Self::Web,
            "webrip" => Self::WebRip,
            "dvd" => Self::Dvd,
            "bluray" => Self::Bluray,
            "blurayraw" | "bluray_raw" => Self::BlurayRaw,
            "workprint" => Self::Workprint,
            "cam" => Self::Cam,
            "telesync" => Self::Telesync,
            "telecine" => Self::Telecine,
            _ => Self::Unknown,
        }
    }

    pub fn to_arr_id(&self, is_movie: bool) -> u32 {
        if is_movie {
            match self {
                Self::Unknown => 0,
                Self::Cam => 1,
                Self::Telesync => 2,
                Self::Telecine => 3,
                Self::Workprint => 4,
                Self::Dvd => 5,
                Self::Television | Self::TelevisionRaw => 6,
                Self::Web => 7,
                Self::WebRip => 8,
                Self::Bluray | Self::BlurayRaw => 9,
            }
        } else {
            match self {
                Self::Unknown => 0,
                Self::Television => 1,
                Self::TelevisionRaw => 2,
                Self::Web => 3,
                Self::WebRip => 4,
                Self::Dvd => 5,
                Self::Bluray => 6,
                Self::BlurayRaw => 7,
                Self::Workprint => 8,
                Self::Cam => 9,
                Self::Telesync => 10,
                Self::Telecine => 11,
            }
        }
    }
}

/// Quality modifier matching Radarr v5 `Modifier` and Sonarr v4 modifier semantics.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum QualityModifier {
    None,
    Regional,
    Screener,
    RawHd,
    BrDisk,
    Remux,
}

impl QualityModifier {
    pub fn parse_arr_str(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "regional" => Self::Regional,
            "screener" => Self::Screener,
            "rawhd" | "raw_hd" => Self::RawHd,
            "brdisk" | "br_disk" => Self::BrDisk,
            "remux" => Self::Remux,
            _ => Self::None,
        }
    }

    pub fn to_arr_id(&self) -> u32 {
        match self {
            Self::None => 0,
            Self::Regional => 1,
            Self::Screener => 2,
            Self::RawHd => 3,
            Self::BrDisk => 4,
            Self::Remux => 5,
        }
    }
}

/// Release revision matching upstream `NzbDrone.Core.Qualities.Revision`:
/// `Real` takes precedence over `Version` (`v1` = normal, `v2` = PROPER/REPACK, etc.).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Revision {
    pub version: u32,
    pub real: u32,
    #[serde(default)]
    pub is_repack: bool,
}

impl Default for Revision {
    fn default() -> Self {
        Self {
            version: 1,
            real: 0,
            is_repack: false,
        }
    }
}

impl PartialOrd for Revision {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Revision {
    fn cmp(&self, other: &Self) -> Ordering {
        self.real
            .cmp(&other.real)
            .then_with(|| self.version.cmp(&other.version))
    }
}

/// Upstream `ProperDownloadTypes` governing PROPER/REPACK upgrade behavior.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum ProperDownloadTypes {
    #[default]
    PreferAndUpgrade,
    DoNotUpgrade,
    DoNotPrefer,
}

impl ProperDownloadTypes {
    pub fn parse(s: &str) -> Self {
        match s.trim().to_ascii_lowercase().as_str() {
            "donotupgrade" | "do_not_upgrade" => Self::DoNotUpgrade,
            "donotprefer" | "do_not_prefer" => Self::DoNotPrefer,
            _ => Self::PreferAndUpgrade,
        }
    }
}

/// Canonical Sonarr v4 (22 qualities) & Radarr v5 (30 qualities) quality taxonomy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ArrQuality {
    Unknown,
    Workprint,
    Cam,
    Telesync,
    Telecine,
    Dvdscr,
    Regional,
    Sdtv,
    Dvd,
    Dvdr,
    Bluray480p,
    Bluray576p,
    Webrip480p,
    Webdl480p,
    Hdtv720p,
    Webrip720p,
    Webdl720p,
    Bluray720p,
    Hdtv1080p,
    RawHd,
    Webrip1080p,
    Webdl1080p,
    Bluray1080p,
    Remux1080p,
    BrDisk,
    Hdtv2160p,
    Webrip2160p,
    Webdl2160p,
    Bluray2160p,
    Remux2160p,
}

impl ArrQuality {
    pub const ALL: &'static [ArrQuality] = &[
        Self::Unknown,
        Self::Workprint,
        Self::Cam,
        Self::Telesync,
        Self::Telecine,
        Self::Dvdscr,
        Self::Regional,
        Self::Sdtv,
        Self::Dvd,
        Self::Dvdr,
        Self::Bluray480p,
        Self::Bluray576p,
        Self::Webrip480p,
        Self::Webdl480p,
        Self::Hdtv720p,
        Self::Webrip720p,
        Self::Webdl720p,
        Self::Bluray720p,
        Self::Hdtv1080p,
        Self::RawHd,
        Self::Webrip1080p,
        Self::Webdl1080p,
        Self::Bluray1080p,
        Self::Remux1080p,
        Self::BrDisk,
        Self::Hdtv2160p,
        Self::Webrip2160p,
        Self::Webdl2160p,
        Self::Bluray2160p,
        Self::Remux2160p,
    ];

    /// Upstream Sonarr v4 numeric quality ID.
    pub fn sonarr_id(&self) -> u32 {
        match self {
            Self::Unknown => 0,
            Self::Sdtv | Self::Workprint | Self::Cam | Self::Telesync | Self::Telecine => 1,
            Self::Dvd | Self::Dvdscr | Self::Regional | Self::Dvdr => 2,
            Self::Webdl1080p => 3,
            Self::Hdtv720p => 4,
            Self::Webdl720p => 5,
            Self::Bluray720p => 6,
            Self::Bluray1080p | Self::BrDisk => 7,
            Self::Webdl480p => 8,
            Self::Hdtv1080p => 9,
            Self::RawHd => 10,
            Self::Webrip480p => 12,
            Self::Bluray480p => 13,
            Self::Webrip720p => 14,
            Self::Webrip1080p => 15,
            Self::Hdtv2160p => 16,
            Self::Webrip2160p => 17,
            Self::Webdl2160p => 18,
            Self::Bluray2160p => 19,
            Self::Remux1080p => 20,
            Self::Remux2160p => 21,
            Self::Bluray576p => 22,
        }
    }

    /// Upstream Radarr v5 numeric quality ID.
    pub fn radarr_id(&self) -> u32 {
        match self {
            Self::Unknown => 0,
            Self::Sdtv => 1,
            Self::Dvd => 2,
            Self::Webdl1080p => 3,
            Self::Hdtv720p => 4,
            Self::Webdl720p => 5,
            Self::Bluray720p => 6,
            Self::Bluray1080p => 7,
            Self::Webdl480p => 8,
            Self::Hdtv1080p => 9,
            Self::RawHd => 10,
            Self::Webrip480p => 12,
            Self::Webrip720p => 14,
            Self::Webrip1080p => 15,
            Self::Hdtv2160p => 16,
            Self::Webrip2160p => 17,
            Self::Webdl2160p => 18,
            Self::Bluray2160p => 19,
            Self::Bluray480p => 20,
            Self::Bluray576p => 21,
            Self::BrDisk => 22,
            Self::Dvdr => 23,
            Self::Workprint => 24,
            Self::Cam => 25,
            Self::Telesync => 26,
            Self::Telecine => 27,
            Self::Dvdscr => 28,
            Self::Regional => 29,
            Self::Remux1080p => 30,
            Self::Remux2160p => 31,
        }
    }

    pub fn from_sonarr_id(id: u32) -> Self {
        match id {
            1 => Self::Sdtv,
            2 => Self::Dvd,
            3 => Self::Webdl1080p,
            4 => Self::Hdtv720p,
            5 => Self::Webdl720p,
            6 => Self::Bluray720p,
            7 => Self::Bluray1080p,
            8 => Self::Webdl480p,
            9 => Self::Hdtv1080p,
            10 => Self::RawHd,
            12 => Self::Webrip480p,
            13 => Self::Bluray480p,
            14 => Self::Webrip720p,
            15 => Self::Webrip1080p,
            16 => Self::Hdtv2160p,
            17 => Self::Webrip2160p,
            18 => Self::Webdl2160p,
            19 => Self::Bluray2160p,
            20 => Self::Remux1080p,
            21 => Self::Remux2160p,
            22 => Self::Bluray576p,
            _ => Self::Unknown,
        }
    }

    pub fn from_radarr_id(id: u32) -> Self {
        match id {
            1 => Self::Sdtv,
            2 => Self::Dvd,
            3 => Self::Webdl1080p,
            4 => Self::Hdtv720p,
            5 => Self::Webdl720p,
            6 => Self::Bluray720p,
            7 => Self::Bluray1080p,
            8 => Self::Webdl480p,
            9 => Self::Hdtv1080p,
            10 => Self::RawHd,
            12 => Self::Webrip480p,
            14 => Self::Webrip720p,
            15 => Self::Webrip1080p,
            16 => Self::Hdtv2160p,
            17 => Self::Webrip2160p,
            18 => Self::Webdl2160p,
            19 => Self::Bluray2160p,
            20 => Self::Bluray480p,
            21 => Self::Bluray576p,
            22 => Self::BrDisk,
            23 => Self::Dvdr,
            24 => Self::Workprint,
            25 => Self::Cam,
            26 => Self::Telesync,
            27 => Self::Telecine,
            28 => Self::Dvdscr,
            29 => Self::Regional,
            30 => Self::Remux1080p,
            31 => Self::Remux2160p,
            _ => Self::Unknown,
        }
    }

    pub fn from_name(name: &str) -> Self {
        match name
            .trim()
            .to_ascii_lowercase()
            .replace([' ', '-', '_'], "")
            .as_str()
        {
            "workprint" => Self::Workprint,
            "cam" => Self::Cam,
            "telesync" => Self::Telesync,
            "telecine" => Self::Telecine,
            "dvdscr" => Self::Dvdscr,
            "regional" => Self::Regional,
            "sdtv" => Self::Sdtv,
            "dvd" => Self::Dvd,
            "dvdr" => Self::Dvdr,
            "bluray480p" => Self::Bluray480p,
            "bluray576p" => Self::Bluray576p,
            "webrip480p" => Self::Webrip480p,
            "webdl480p" => Self::Webdl480p,
            "hdtv720p" => Self::Hdtv720p,
            "webrip720p" => Self::Webrip720p,
            "webdl720p" => Self::Webdl720p,
            "bluray720p" => Self::Bluray720p,
            "hdtv1080p" => Self::Hdtv1080p,
            "rawhd" => Self::RawHd,
            "webrip1080p" => Self::Webrip1080p,
            "webdl1080p" => Self::Webdl1080p,
            "bluray1080p" => Self::Bluray1080p,
            "remux1080p" | "bluray1080premux" => Self::Remux1080p,
            "brdisk" => Self::BrDisk,
            "hdtv2160p" => Self::Hdtv2160p,
            "webrip2160p" => Self::Webrip2160p,
            "webdl2160p" => Self::Webdl2160p,
            "bluray2160p" => Self::Bluray2160p,
            "remux2160p" | "bluray2160premux" => Self::Remux2160p,
            _ => Self::Unknown,
        }
    }

    pub fn title(&self) -> &'static str {
        match self {
            Self::Unknown => "Unknown",
            Self::Workprint => "WORKPRINT",
            Self::Cam => "CAM",
            Self::Telesync => "TELESYNC",
            Self::Telecine => "TELECINE",
            Self::Dvdscr => "DVDSCR",
            Self::Regional => "REGIONAL",
            Self::Sdtv => "SDTV",
            Self::Dvd => "DVD",
            Self::Dvdr => "DVD-R",
            Self::Bluray480p => "Bluray-480p",
            Self::Bluray576p => "Bluray-576p",
            Self::Webrip480p => "WEBRip-480p",
            Self::Webdl480p => "WEBDL-480p",
            Self::Hdtv720p => "HDTV-720p",
            Self::Webrip720p => "WEBRip-720p",
            Self::Webdl720p => "WEBDL-720p",
            Self::Bluray720p => "Bluray-720p",
            Self::Hdtv1080p => "HDTV-1080p",
            Self::RawHd => "Raw-HD",
            Self::Webrip1080p => "WEBRip-1080p",
            Self::Webdl1080p => "WEBDL-1080p",
            Self::Bluray1080p => "Bluray-1080p",
            Self::Remux1080p => "Remux-1080p",
            Self::BrDisk => "BR-DISK",
            Self::Hdtv2160p => "HDTV-2160p",
            Self::Webrip2160p => "WEBRip-2160p",
            Self::Webdl2160p => "WEBDL-2160p",
            Self::Bluray2160p => "Bluray-2160p",
            Self::Remux2160p => "Remux-2160p",
        }
    }

    pub fn source(&self) -> QualitySource {
        match self {
            Self::Unknown => QualitySource::Unknown,
            Self::Workprint => QualitySource::Workprint,
            Self::Cam => QualitySource::Cam,
            Self::Telesync => QualitySource::Telesync,
            Self::Telecine => QualitySource::Telecine,
            Self::Dvdscr | Self::Regional | Self::Dvd | Self::Dvdr => QualitySource::Dvd,
            Self::Sdtv | Self::Hdtv720p | Self::Hdtv1080p | Self::Hdtv2160p => {
                QualitySource::Television
            }
            Self::RawHd => QualitySource::TelevisionRaw,
            Self::Webrip480p | Self::Webrip720p | Self::Webrip1080p | Self::Webrip2160p => {
                QualitySource::WebRip
            }
            Self::Webdl480p | Self::Webdl720p | Self::Webdl1080p | Self::Webdl2160p => {
                QualitySource::Web
            }
            Self::Bluray480p
            | Self::Bluray576p
            | Self::Bluray720p
            | Self::Bluray1080p
            | Self::Bluray2160p
            | Self::Remux1080p
            | Self::Remux2160p
            | Self::BrDisk => QualitySource::Bluray,
        }
    }

    pub fn resolution_px(&self) -> u32 {
        match self {
            Self::Unknown
            | Self::Workprint
            | Self::Cam
            | Self::Telesync
            | Self::Telecine
            | Self::Dvd => 0,
            Self::Dvdscr
            | Self::Regional
            | Self::Sdtv
            | Self::Dvdr
            | Self::Bluray480p
            | Self::Webrip480p
            | Self::Webdl480p => 480,
            Self::Bluray576p => 576,
            Self::Hdtv720p | Self::Webrip720p | Self::Webdl720p | Self::Bluray720p => 720,
            Self::Hdtv1080p
            | Self::RawHd
            | Self::Webrip1080p
            | Self::Webdl1080p
            | Self::Bluray1080p
            | Self::Remux1080p
            | Self::BrDisk => 1080,
            Self::Hdtv2160p
            | Self::Webrip2160p
            | Self::Webdl2160p
            | Self::Bluray2160p
            | Self::Remux2160p => 2160,
        }
    }

    /// Canonical ascending quality rank (higher = better quality).
    /// Distinguishes `Unknown`/`Cam`/`Dvd` and same-resolution tiers
    /// (`HDTV-1080p < WEBRip-1080p < WEBDL-1080p < Bluray-1080p < Remux-1080p`).
    pub fn canonical_rank(&self) -> usize {
        Self::ALL.iter().position(|q| q == self).unwrap_or(0)
    }

    pub fn modifier(&self) -> QualityModifier {
        match self {
            Self::Regional => QualityModifier::Regional,
            Self::Dvdscr => QualityModifier::Screener,
            Self::RawHd => QualityModifier::RawHd,
            Self::BrDisk => QualityModifier::BrDisk,
            Self::Dvdr | Self::Remux1080p | Self::Remux2160p => QualityModifier::Remux,
            _ => QualityModifier::None,
        }
    }

    pub fn is_raw_disk(&self) -> bool {
        matches!(self, Self::BrDisk | Self::Dvdr)
    }

    /// Fallback score weight compatible with legacy `evaluate_release` callers.
    pub fn legacy_weight_score(&self) -> i32 {
        match self {
            Self::Unknown => 50,
            Self::Workprint | Self::Cam | Self::Telesync | Self::Telecine => -4950,
            Self::Dvdscr | Self::Regional => 100,
            Self::Sdtv => 300,
            Self::Dvd | Self::Dvdr => 250,
            Self::Webrip480p | Self::Bluray480p => 400,
            Self::Webdl480p => 500,
            Self::Bluray576p => 500,
            Self::Hdtv720p => 600,
            Self::Webrip720p => 700,
            Self::Webdl720p => 800,
            Self::Bluray720p => 900,
            Self::Hdtv1080p | Self::RawHd => 900,
            Self::Webrip1080p => 1000,
            Self::Webdl1080p => 1100,
            Self::Bluray1080p | Self::BrDisk => 1200,
            Self::Remux1080p => 1350,
            Self::Hdtv2160p => 1150,
            Self::Webrip2160p => 1250,
            Self::Webdl2160p => 1350,
            Self::Bluray2160p => 1450,
            Self::Remux2160p => 1600,
        }
    }
}

/// Paired quality and revision matching Sonarr/Radarr `QualityModel`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualityModel {
    pub quality: ArrQuality,
    pub revision: Revision,
}

impl Default for QualityModel {
    fn default() -> Self {
        Self {
            quality: ArrQuality::Unknown,
            revision: Revision::default(),
        }
    }
}

/// Per-quality size bounds (MB per minute of runtime) matching `QualityDefinition.cs`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct QualityDefinition {
    pub quality: ArrQuality,
    pub title: String,
    pub weight: u32,
    pub min_size: Option<f64>,
    pub max_size: Option<f64>,
    pub preferred_size: Option<f64>,
    pub group_name: Option<String>,
}

impl QualityDefinition {
    fn new(
        quality: ArrQuality,
        weight: u32,
        min_size: Option<f64>,
        max_size: Option<f64>,
        preferred_size: Option<f64>,
        group_name: Option<&str>,
    ) -> Self {
        Self {
            quality,
            title: quality.title().to_string(),
            weight,
            min_size,
            max_size,
            preferred_size,
            group_name: group_name.map(ToOwned::to_owned),
        }
    }

    /// Upstream Sonarr v4 `Quality.DefaultQualityDefinitions`.
    pub fn default_sonarr_definitions() -> Vec<Self> {
        use ArrQuality::*;
        vec![
            Self::new(Unknown, 1, Some(1.0), Some(199.9), Some(95.0), None),
            Self::new(Sdtv, 2, Some(2.0), Some(100.0), Some(95.0), None),
            Self::new(
                Webrip480p,
                3,
                Some(2.0),
                Some(100.0),
                Some(95.0),
                Some("WEB 480p"),
            ),
            Self::new(
                Webdl480p,
                3,
                Some(2.0),
                Some(100.0),
                Some(95.0),
                Some("WEB 480p"),
            ),
            Self::new(Dvd, 4, Some(2.0), Some(100.0), Some(95.0), None),
            Self::new(Bluray480p, 5, Some(2.0), Some(100.0), Some(95.0), None),
            Self::new(Bluray576p, 6, Some(2.0), Some(100.0), Some(95.0), None),
            Self::new(Hdtv720p, 7, Some(3.0), Some(125.0), Some(95.0), None),
            Self::new(Hdtv1080p, 8, Some(4.0), Some(125.0), Some(95.0), None),
            Self::new(RawHd, 9, Some(4.0), None, Some(95.0), None),
            Self::new(
                Webrip720p,
                10,
                Some(3.0),
                Some(130.0),
                Some(95.0),
                Some("WEB 720p"),
            ),
            Self::new(
                Webdl720p,
                10,
                Some(3.0),
                Some(130.0),
                Some(95.0),
                Some("WEB 720p"),
            ),
            Self::new(Bluray720p, 11, Some(4.0), Some(130.0), Some(95.0), None),
            Self::new(
                Webrip1080p,
                12,
                Some(4.0),
                Some(130.0),
                Some(95.0),
                Some("WEB 1080p"),
            ),
            Self::new(
                Webdl1080p,
                12,
                Some(4.0),
                Some(130.0),
                Some(95.0),
                Some("WEB 1080p"),
            ),
            Self::new(Bluray1080p, 13, Some(4.0), Some(155.0), Some(95.0), None),
            Self::new(Remux1080p, 14, Some(35.0), None, Some(95.0), None),
            Self::new(Hdtv2160p, 15, Some(35.0), Some(199.9), Some(95.0), None),
            Self::new(
                Webrip2160p,
                16,
                Some(35.0),
                Some(199.9),
                Some(95.0),
                Some("WEB 2160p"),
            ),
            Self::new(
                Webdl2160p,
                16,
                Some(35.0),
                Some(199.9),
                Some(95.0),
                Some("WEB 2160p"),
            ),
            Self::new(Bluray2160p, 17, Some(35.0), Some(199.9), Some(95.0), None),
            Self::new(Remux2160p, 18, Some(35.0), None, Some(95.0), None),
        ]
    }

    /// Upstream Radarr v5 `Quality.DefaultQualityDefinitions`.
    pub fn default_radarr_definitions() -> Vec<Self> {
        use ArrQuality::*;
        vec![
            Self::new(Unknown, 1, Some(0.0), Some(100.0), Some(95.0), None),
            Self::new(Workprint, 2, Some(0.0), Some(100.0), Some(95.0), None),
            Self::new(Cam, 3, Some(0.0), Some(100.0), Some(95.0), None),
            Self::new(Telesync, 4, Some(0.0), Some(100.0), Some(95.0), None),
            Self::new(Telecine, 5, Some(0.0), Some(100.0), Some(95.0), None),
            Self::new(Regional, 6, Some(0.0), Some(100.0), Some(95.0), None),
            Self::new(Dvdscr, 7, Some(0.0), Some(100.0), Some(95.0), None),
            Self::new(Sdtv, 8, Some(0.0), Some(100.0), Some(95.0), None),
            Self::new(Dvd, 9, Some(0.0), Some(100.0), Some(95.0), None),
            Self::new(Dvdr, 10, Some(0.0), Some(100.0), Some(95.0), None),
            Self::new(
                Webdl480p,
                11,
                Some(0.0),
                Some(100.0),
                Some(95.0),
                Some("WEB 480p"),
            ),
            Self::new(
                Webrip480p,
                11,
                Some(0.0),
                Some(100.0),
                Some(95.0),
                Some("WEB 480p"),
            ),
            Self::new(Bluray480p, 12, Some(0.0), Some(100.0), Some(95.0), None),
            Self::new(Bluray576p, 13, Some(0.0), Some(100.0), Some(95.0), None),
            Self::new(Hdtv720p, 14, Some(0.0), Some(100.0), Some(95.0), None),
            Self::new(
                Webdl720p,
                15,
                Some(0.0),
                Some(100.0),
                Some(95.0),
                Some("WEB 720p"),
            ),
            Self::new(
                Webrip720p,
                15,
                Some(0.0),
                Some(100.0),
                Some(95.0),
                Some("WEB 720p"),
            ),
            Self::new(Bluray720p, 16, Some(0.0), Some(100.0), Some(95.0), None),
            Self::new(Hdtv1080p, 17, Some(0.0), Some(100.0), Some(95.0), None),
            Self::new(
                Webdl1080p,
                18,
                Some(0.0),
                Some(100.0),
                Some(95.0),
                Some("WEB 1080p"),
            ),
            Self::new(
                Webrip1080p,
                18,
                Some(0.0),
                Some(100.0),
                Some(95.0),
                Some("WEB 1080p"),
            ),
            Self::new(Bluray1080p, 19, Some(0.0), Some(100.0), Some(95.0), None),
            Self::new(Remux1080p, 20, Some(0.0), None, Some(95.0), None),
            Self::new(Hdtv2160p, 21, Some(0.0), Some(199.9), Some(95.0), None),
            Self::new(
                Webdl2160p,
                22,
                Some(0.0),
                Some(199.9),
                Some(95.0),
                Some("WEB 2160p"),
            ),
            Self::new(
                Webrip2160p,
                22,
                Some(0.0),
                Some(199.9),
                Some(95.0),
                Some("WEB 2160p"),
            ),
            Self::new(Bluray2160p, 23, Some(0.0), Some(199.9), Some(95.0), None),
            Self::new(Remux2160p, 24, Some(0.0), None, Some(95.0), None),
            Self::new(BrDisk, 25, Some(0.0), None, Some(95.0), None),
            Self::new(RawHd, 26, Some(0.0), None, Some(95.0), None),
        ]
    }

    pub fn merge_overrides(mut defaults: Vec<Self>, overrides: &[Self]) -> Vec<Self> {
        for ov in overrides {
            if let Some(existing) = defaults.iter_mut().find(|d| d.quality == ov.quality) {
                existing.min_size = ov.min_size.or(existing.min_size);
                existing.max_size = ov.max_size;
                existing.preferred_size = ov.preferred_size.or(existing.preferred_size);
                if !ov.title.is_empty() {
                    existing.title = ov.title.clone();
                }
            } else {
                defaults.push(ov.clone());
            }
        }
        defaults
    }
}

/// Language identifiers matching `NzbDrone.Core.Languages.Language`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Language {
    Unknown,
    Any,
    Original,
    English,
    French,
    Spanish,
    German,
    Italian,
    Danish,
    Dutch,
    Japanese,
    Icelandic,
    Chinese,
    Russian,
    Polish,
    Vietnamese,
    Swedish,
    Norwegian,
    Finnish,
    Turkish,
    Portuguese,
    Flemish,
    Greek,
    Korean,
    Hungarian,
    Hebrew,
    Lithuanian,
    Czech,
    Hindi,
    Romanian,
    Thai,
    Bulgarian,
    PortugueseBrazil,
    Arabic,
    Ukrainian,
    Persian,
    Bengali,
    Slovak,
    Latvian,
    SpanishLatino,
    Catalan,
    Croatian,
    Serbian,
    Bosnian,
    Estonian,
    Tamil,
    Indonesian,
    Telugu,
    Macedonian,
    Slovenian,
    Malayalam,
    Kannada,
    Albanian,
    Afrikaans,
    Multi,
}

impl Language {
    pub fn from_arr_id(id: i32) -> Self {
        match id {
            -2 => Self::Original,
            -1 => Self::Any,
            0 => Self::Unknown,
            1 => Self::English,
            2 => Self::French,
            3 => Self::Spanish,
            4 => Self::German,
            5 => Self::Italian,
            6 => Self::Danish,
            7 => Self::Dutch,
            8 => Self::Japanese,
            9 => Self::Icelandic,
            10 => Self::Chinese,
            11 => Self::Russian,
            12 => Self::Polish,
            13 => Self::Vietnamese,
            14 => Self::Swedish,
            15 => Self::Norwegian,
            16 => Self::Finnish,
            17 => Self::Turkish,
            18 => Self::Portuguese,
            19 => Self::Flemish,
            20 => Self::Greek,
            21 => Self::Korean,
            22 => Self::Hungarian,
            23 => Self::Hebrew,
            24 => Self::Lithuanian,
            25 => Self::Czech,
            26 => Self::Hindi,
            27 => Self::Romanian,
            28 => Self::Thai,
            29 => Self::Bulgarian,
            30 => Self::PortugueseBrazil,
            31 => Self::Arabic,
            32 => Self::Ukrainian,
            33 => Self::Persian,
            34 => Self::Bengali,
            35 => Self::Slovak,
            36 => Self::Latvian,
            37 => Self::SpanishLatino,
            38 => Self::Catalan,
            39 => Self::Croatian,
            40 => Self::Serbian,
            41 => Self::Bosnian,
            42 => Self::Estonian,
            43 => Self::Tamil,
            44 => Self::Indonesian,
            45 => Self::Telugu,
            46 => Self::Macedonian,
            47 => Self::Slovenian,
            48 => Self::Malayalam,
            49 => Self::Kannada,
            50 => Self::Albanian,
            51 => Self::Afrikaans,
            _ => Self::Unknown,
        }
    }

    pub fn from_name(name: &str) -> Self {
        match name
            .trim()
            .to_ascii_lowercase()
            .replace(['_', '-', ' '], "")
            .as_str()
        {
            "any" => Self::Any,
            "original" => Self::Original,
            "english" | "en" | "eng" => Self::English,
            "french" | "fr" | "fre" | "vff" | "vfq" | "truefrench" => Self::French,
            "spanish" | "es" | "spa" | "castellano" => Self::Spanish,
            "spanishlatino" | "latino" => Self::SpanishLatino,
            "german" | "de" | "ger" | "deu" => Self::German,
            "italian" | "it" | "ita" => Self::Italian,
            "danish" | "da" | "dan" => Self::Danish,
            "dutch" | "nl" | "nld" => Self::Dutch,
            "japanese" | "ja" | "jpn" | "jap" => Self::Japanese,
            "icelandic" | "is" | "isl" => Self::Icelandic,
            "chinese" | "zh" | "chi" | "zho" | "mandarin" | "cantonese" => Self::Chinese,
            "russian" | "ru" | "rus" => Self::Russian,
            "polish" | "pl" | "pol" => Self::Polish,
            "vietnamese" | "vi" | "vie" => Self::Vietnamese,
            "swedish" | "sv" | "swe" => Self::Swedish,
            "norwegian" | "no" | "nor" => Self::Norwegian,
            "finnish" | "fi" | "fin" => Self::Finnish,
            "turkish" | "tr" | "tur" => Self::Turkish,
            "portuguese" | "pt" | "por" => Self::Portuguese,
            "portuguesebrazil" | "ptbr" | "brazilian" => Self::PortugueseBrazil,
            "flemish" => Self::Flemish,
            "greek" | "el" | "gre" => Self::Greek,
            "korean" | "ko" | "kor" => Self::Korean,
            "hungarian" | "hu" | "hun" => Self::Hungarian,
            "hebrew" | "he" | "heb" => Self::Hebrew,
            "lithuanian" | "lt" | "lit" => Self::Lithuanian,
            "czech" | "cs" | "cze" => Self::Czech,
            "hindi" | "hi" | "hin" => Self::Hindi,
            "romanian" | "ro" | "rum" => Self::Romanian,
            "thai" | "th" | "tha" => Self::Thai,
            "bulgarian" | "bg" | "bul" => Self::Bulgarian,
            "arabic" | "ar" | "ara" => Self::Arabic,
            "ukrainian" | "uk" | "ukr" => Self::Ukrainian,
            "persian" | "fa" | "per" => Self::Persian,
            "bengali" | "bn" | "ben" => Self::Bengali,
            "slovak" | "sk" | "slo" => Self::Slovak,
            "latvian" | "lv" | "lav" => Self::Latvian,
            "catalan" | "ca" | "cat" => Self::Catalan,
            "croatian" | "hr" | "hrv" => Self::Croatian,
            "serbian" | "sr" | "srp" => Self::Serbian,
            "bosnian" | "bs" | "bos" => Self::Bosnian,
            "estonian" | "et" | "est" => Self::Estonian,
            "tamil" | "ta" | "tam" => Self::Tamil,
            "indonesian" | "id" | "ind" => Self::Indonesian,
            "telugu" | "te" | "tel" => Self::Telugu,
            "macedonian" | "mk" | "mkd" => Self::Macedonian,
            "slovenian" | "sl" | "slv" => Self::Slovenian,
            "malayalam" | "ml" | "mal" => Self::Malayalam,
            "kannada" | "kn" | "kan" => Self::Kannada,
            "albanian" | "sq" | "alb" => Self::Albanian,
            "afrikaans" | "af" | "afr" => Self::Afrikaans,
            "multi" | "dualaudio" => Self::Multi,
            _ => Self::Unknown,
        }
    }

    pub fn iso_two_letter(&self) -> &'static str {
        match self {
            Self::English => "en",
            Self::French => "fr",
            Self::Spanish | Self::SpanishLatino => "es",
            Self::German => "de",
            Self::Italian => "it",
            Self::Danish => "da",
            Self::Dutch | Self::Flemish => "nl",
            Self::Japanese => "ja",
            Self::Icelandic => "is",
            Self::Chinese => "zh",
            Self::Russian => "ru",
            Self::Polish => "pl",
            Self::Vietnamese => "vi",
            Self::Swedish => "sv",
            Self::Norwegian => "no",
            Self::Finnish => "fi",
            Self::Turkish => "tr",
            Self::Portuguese | Self::PortugueseBrazil => "pt",
            Self::Greek => "el",
            Self::Korean => "ko",
            Self::Hungarian => "hu",
            Self::Hebrew => "he",
            Self::Lithuanian => "lt",
            Self::Czech => "cs",
            Self::Hindi => "hi",
            Self::Romanian => "ro",
            Self::Thai => "th",
            Self::Bulgarian => "bg",
            Self::Arabic => "ar",
            Self::Ukrainian => "uk",
            Self::Persian => "fa",
            Self::Bengali => "bn",
            Self::Slovak => "sk",
            Self::Latvian => "lv",
            Self::Catalan => "ca",
            Self::Croatian => "hr",
            Self::Serbian => "sr",
            Self::Bosnian => "bs",
            Self::Estonian => "et",
            Self::Tamil => "ta",
            Self::Indonesian => "id",
            Self::Telugu => "te",
            Self::Macedonian => "mk",
            Self::Slovenian => "sl",
            Self::Malayalam => "ml",
            Self::Kannada => "kn",
            Self::Albanian => "sq",
            Self::Afrikaans => "af",
            Self::Multi => "mul",
            Self::Unknown | Self::Any | Self::Original => "und",
        }
    }

    pub fn to_arr_id(&self) -> i32 {
        match self {
            Self::Original => -2,
            Self::Any => -1,
            Self::Unknown | Self::Multi => 0,
            Self::English => 1,
            Self::French => 2,
            Self::Spanish => 3,
            Self::German => 4,
            Self::Italian => 5,
            Self::Danish => 6,
            Self::Dutch => 7,
            Self::Japanese => 8,
            Self::Icelandic => 9,
            Self::Chinese => 10,
            Self::Russian => 11,
            Self::Polish => 12,
            Self::Vietnamese => 13,
            Self::Swedish => 14,
            Self::Norwegian => 15,
            Self::Finnish => 16,
            Self::Turkish => 17,
            Self::Portuguese => 18,
            Self::Flemish => 19,
            Self::Greek => 20,
            Self::Korean => 21,
            Self::Hungarian => 22,
            Self::Hebrew => 23,
            Self::Lithuanian => 24,
            Self::Czech => 25,
            Self::Hindi => 26,
            Self::Romanian => 27,
            Self::Thai => 28,
            Self::Bulgarian => 29,
            Self::PortugueseBrazil => 30,
            Self::Arabic => 31,
            Self::Ukrainian => 32,
            Self::Persian => 33,
            Self::Bengali => 34,
            Self::Slovak => 35,
            Self::Latvian => 36,
            Self::SpanishLatino => 37,
            Self::Catalan => 38,
            Self::Croatian => 39,
            Self::Serbian => 40,
            Self::Bosnian => 41,
            Self::Estonian => 42,
            Self::Tamil => 43,
            Self::Indonesian => 44,
            Self::Telugu => 45,
            Self::Macedonian => 46,
            Self::Slovenian => 47,
            Self::Malayalam => 48,
            Self::Kannada => 49,
            Self::Albanian => 50,
            Self::Afrikaans => 51,
        }
    }

    pub fn arr_name(&self) -> &'static str {
        match self {
            Self::Original => "Original",
            Self::Any => "Any",
            Self::Unknown => "Unknown",
            Self::English => "English",
            Self::French => "French",
            Self::Spanish => "Spanish",
            Self::German => "German",
            Self::Italian => "Italian",
            Self::Danish => "Danish",
            Self::Dutch => "Dutch",
            Self::Japanese => "Japanese",
            Self::Icelandic => "Icelandic",
            Self::Chinese => "Chinese",
            Self::Russian => "Russian",
            Self::Polish => "Polish",
            Self::Vietnamese => "Vietnamese",
            Self::Swedish => "Swedish",
            Self::Norwegian => "Norwegian",
            Self::Finnish => "Finnish",
            Self::Turkish => "Turkish",
            Self::Portuguese => "Portuguese",
            Self::Flemish => "Flemish",
            Self::Greek => "Greek",
            Self::Korean => "Korean",
            Self::Hungarian => "Hungarian",
            Self::Hebrew => "Hebrew",
            Self::Lithuanian => "Lithuanian",
            Self::Czech => "Czech",
            Self::Hindi => "Hindi",
            Self::Romanian => "Romanian",
            Self::Thai => "Thai",
            Self::Bulgarian => "Bulgarian",
            Self::PortugueseBrazil => "Portuguese (Brazil)",
            Self::Arabic => "Arabic",
            Self::Ukrainian => "Ukrainian",
            Self::Persian => "Persian",
            Self::Bengali => "Bengali",
            Self::Slovak => "Slovak",
            Self::Latvian => "Latvian",
            Self::SpanishLatino => "Spanish (Latino)",
            Self::Catalan => "Catalan",
            Self::Croatian => "Croatian",
            Self::Serbian => "Serbian",
            Self::Bosnian => "Bosnian",
            Self::Estonian => "Estonian",
            Self::Tamil => "Tamil",
            Self::Indonesian => "Indonesian",
            Self::Telugu => "Telugu",
            Self::Macedonian => "Macedonian",
            Self::Slovenian => "Slovenian",
            Self::Malayalam => "Malayalam",
            Self::Kannada => "Kannada",
            Self::Albanian => "Albanian",
            Self::Afrikaans => "Afrikaans",
            Self::Multi => "Multi",
        }
    }
}

/// Bitflags matching `NzbDrone.Core.Parser.Model.IndexerFlags`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct IndexerFlags(pub u32);

impl IndexerFlags {
    pub const NONE: u32 = 0;
    pub const G_FREELEECH: u32 = 1 << 0; // 1
    pub const G_HALFLEECH: u32 = 1 << 1; // 2
    pub const G_DOUBLE_UPLOAD: u32 = 1 << 2; // 4
    pub const PTP_GOLDEN: u32 = 1 << 3; // 8
    pub const PTP_APPROVED: u32 = 1 << 4; // 16
    pub const HDB_INTERNAL: u32 = 1 << 5; // 32
    pub const G_INTERNAL: u32 = 1 << 5; // 32
    pub const G_SCENE: u32 = 1 << 6; // 64
    pub const G_FREELEECH_75: u32 = 1 << 7; // 128
    pub const G_FREELEECH_25: u32 = 1 << 8; // 256
    pub const NUKED: u32 = 1 << 11; // 2048

    pub fn from_bitmask(bits: u32) -> Self {
        Self(bits)
    }

    pub fn has_flag(self, flag: u32) -> bool {
        flag != 0 && (self.0 & flag) == flag
    }

    pub fn with_flag(mut self, flag: u32) -> Self {
        self.0 |= flag;
        self
    }

    /// Normalize Sonarr v4 or Radarr v5 `IndexerFlag` bitmask/IDs into canonical `IndexerFlags` bits.
    pub fn from_arr_flag_id(flag: u32, is_movie: bool) -> u32 {
        if is_movie {
            let mut out = 0u32;
            if flag & 1 != 0 {
                out |= Self::G_FREELEECH;
            }
            if flag & 2 != 0 {
                out |= Self::G_HALFLEECH;
            }
            if flag & 4 != 0 {
                out |= Self::G_DOUBLE_UPLOAD;
            }
            if flag & 8 != 0 {
                out |= Self::PTP_GOLDEN;
            }
            if flag & 16 != 0 {
                out |= Self::PTP_APPROVED;
            }
            if flag & 32 != 0 {
                out |= Self::G_INTERNAL;
            }
            if flag & 64 != 0 {
                out |= Self::G_SCENE;
            }
            if flag & 128 != 0 {
                out |= Self::G_FREELEECH_75;
            }
            if flag & 256 != 0 {
                out |= Self::G_FREELEECH_25;
            }
            if (flag & 512 != 0) || (flag & 2048 != 0) {
                out |= Self::NUKED;
            }
            out
        } else {
            let mut out = 0u32;
            if flag & 1 != 0 {
                out |= Self::G_FREELEECH;
            }
            if flag & 2 != 0 {
                out |= Self::G_HALFLEECH;
            }
            if flag & 4 != 0 {
                out |= Self::G_DOUBLE_UPLOAD;
            }
            if flag & 8 != 0 {
                out |= Self::G_INTERNAL;
            }
            if flag & 16 != 0 {
                out |= Self::G_SCENE;
            }
            if flag & 32 != 0 {
                out |= Self::G_FREELEECH_75;
            }
            if flag & 64 != 0 {
                out |= Self::G_FREELEECH_25;
            }
            if (flag & 128 != 0) || (flag & 2048 != 0) {
                out |= Self::NUKED;
            }
            out
        }
    }

    /// Convert a canonical `IndexerFlags` bitmask back into Radarr or Sonarr v3 numeric flag IDs.
    pub fn to_arr_flag_id(canonical_flag: u32, is_movie: bool) -> u32 {
        if is_movie {
            canonical_flag
        } else {
            let mut out = 0u32;
            if canonical_flag & Self::G_FREELEECH != 0 {
                out |= 1;
            }
            if canonical_flag & Self::G_HALFLEECH != 0 {
                out |= 2;
            }
            if canonical_flag & Self::G_DOUBLE_UPLOAD != 0 {
                out |= 4;
            }
            if canonical_flag & Self::G_INTERNAL != 0 {
                out |= 8;
            }
            if canonical_flag & Self::G_SCENE != 0 {
                out |= 16;
            }
            if canonical_flag & Self::G_FREELEECH_75 != 0 {
                out |= 32;
            }
            if canonical_flag & Self::G_FREELEECH_25 != 0 {
                out |= 64;
            }
            if canonical_flag & Self::NUKED != 0 {
                out |= 128;
            }
            out
        }
    }

    pub fn parse_arr_str(s: &str) -> u32 {
        match s
            .trim()
            .to_ascii_lowercase()
            .replace(['_', '-', ' '], "")
            .as_str()
        {
            "gfreeleech" | "freeleech" => Self::G_FREELEECH,
            "ghalfleech" | "halfleech" => Self::G_HALFLEECH,
            "gdoubleupload" | "doubleupload" => Self::G_DOUBLE_UPLOAD,
            "ptpgolden" | "golden" => Self::PTP_GOLDEN,
            "ptpapproved" | "approved" => Self::PTP_APPROVED,
            "hdbinternal" | "ginternal" | "internal" => Self::G_INTERNAL,
            "gscene" | "scene" => Self::G_SCENE,
            "gfreeleech75" | "freeleech75" => Self::G_FREELEECH_75,
            "gfreeleech25" | "freeleech25" => Self::G_FREELEECH_25,
            "nuked" => Self::NUKED,
            _ => 0,
        }
    }

    pub fn from_torznab_factors(
        is_freeleech: bool,
        download_factor: f64,
        upload_factor: f64,
        extra: &std::collections::BTreeMap<String, String>,
    ) -> Self {
        let mut bits = 0u32;
        if is_freeleech || download_factor <= 0.0 {
            bits |= Self::G_FREELEECH;
        } else if (download_factor - 0.5).abs() < 0.01 {
            bits |= Self::G_HALFLEECH;
        } else if (download_factor - 0.25).abs() < 0.01 {
            bits |= Self::G_FREELEECH_75;
        } else if (download_factor - 0.75).abs() < 0.01 {
            bits |= Self::G_FREELEECH_25;
        }
        if upload_factor >= 2.0 {
            bits |= Self::G_DOUBLE_UPLOAD;
        }
        if let Some(tags) = extra.get("tag").or_else(|| extra.get("tags")) {
            let l = tags.to_ascii_lowercase();
            if l.contains("freeleech") {
                bits |= Self::G_FREELEECH;
            }
            if l.contains("internal") {
                bits |= Self::G_INTERNAL;
            }
            if l.contains("scene") {
                bits |= Self::G_SCENE;
            }
            if l.contains("golden") {
                bits |= Self::PTP_GOLDEN;
            }
            if l.contains("approved") {
                bits |= Self::PTP_APPROVED;
            }
            if l.contains("nuked") {
                bits |= Self::NUKED;
            }
        }
        if extra
            .get("internal")
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        {
            bits |= Self::G_INTERNAL;
        }
        if extra
            .get("scene")
            .is_some_and(|v| v == "1" || v.eq_ignore_ascii_case("true"))
        {
            bits |= Self::G_SCENE;
        }
        Self(bits)
    }

    /// Upstream Radarr `DownloadDecisionComparer.ScoreFlags` weighting.
    pub fn score(self) -> i32 {
        let mut s = 0;
        if self.has_flag(Self::PTP_GOLDEN) {
            s += 2;
        }
        if self.has_flag(Self::PTP_APPROVED) {
            s += 2;
        }
        if self.has_flag(Self::G_INTERNAL) {
            s += 1;
        }
        if self.has_flag(Self::G_FREELEECH) {
            s += 1;
        }
        s
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn revision_ordering_prefers_real_then_version() {
        let normal = Revision::default();
        let proper = Revision {
            version: 2,
            real: 0,
            is_repack: false,
        };
        let repack2 = Revision {
            version: 3,
            real: 0,
            is_repack: true,
        };
        let real = Revision {
            version: 1,
            real: 1,
            is_repack: false,
        };
        assert!(proper > normal);
        assert!(repack2 > proper);
        assert!(real > repack2);
    }

    #[test]
    fn default_quality_definitions_cover_sonarr_and_radarr() {
        assert_eq!(QualityDefinition::default_sonarr_definitions().len(), 22);
        assert_eq!(QualityDefinition::default_radarr_definitions().len(), 30);
    }
}
