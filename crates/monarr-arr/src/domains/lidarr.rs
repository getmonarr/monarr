use crate::{sanitize_path_segment, ArrEcosystemRegistry};
use monarr_core::{
    ArrCatalogDomain, ArrModuleMeta, CatalogItem, CatalogNode, DomainScoreResult, ExternalIdRef,
    ExternalIdScheme, MediaKind, ModuleId, ReleaseGateStatus, SearchQuery,
};
use monarr_scoring::{evaluate_release, QualityProfile};
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::OnceLock;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioCodec {
    Flac,
    Alac,
    Wav,
    Mp3,
    Aac,
    Opus,
    Ogg,
    Unknown,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AudioSource {
    Web,
    Cd,
    Vinyl,
    Sacd,
    Dvd,
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AudioReleaseMeta {
    pub codec: AudioCodec,
    pub bit_depth: Option<u8>,
    pub sample_rate_hz: Option<u32>,
    pub bitrate_kbps: Option<u16>,
    pub vbr_preset: Option<String>,
    pub source: AudioSource,
    pub disc_number: Option<u32>,
    pub track_number: Option<u32>,
    pub has_cue: bool,
    pub has_log: bool,
    pub is_lossless: bool,
    pub year: Option<u16>,
}

/// Extract audio codec, bit depth, sample rate, source media, disc/track indices, and log/cue flags
/// from a music release title or filename.
pub fn parse_audio_release_meta(raw: &str) -> AudioReleaseMeta {
    static BIT_DEPTH_RE: OnceLock<Regex> = OnceLock::new();
    static SAMPLE_RATE_RE: OnceLock<Regex> = OnceLock::new();
    static BITRATE_RE: OnceLock<Regex> = OnceLock::new();
    static DISC_RE: OnceLock<Regex> = OnceLock::new();
    static TRACK_RE: OnceLock<Regex> = OnceLock::new();
    static YEAR_RE: OnceLock<Regex> = OnceLock::new();
    static TOKEN_SPLIT_RE: OnceLock<Regex> = OnceLock::new();

    let upper = raw.to_ascii_uppercase();
    let tokens: Vec<&str> = TOKEN_SPLIT_RE
        .get_or_init(|| Regex::new(r"[^A-Z0-9]+").expect("valid audio token regex"))
        .split(&upper)
        .filter(|t| !t.is_empty())
        .collect();

    let has_token = |needle: &str| tokens.iter().any(|t| *t == needle);

    let codec = if has_token("FLAC") {
        AudioCodec::Flac
    } else if has_token("ALAC") || has_token("M4A") && upper.contains("ALAC") {
        AudioCodec::Alac
    } else if has_token("WAV") || has_token("PCM") {
        AudioCodec::Wav
    } else if has_token("MP3") || has_token("320") || has_token("V0") || has_token("V2") {
        AudioCodec::Mp3
    } else if has_token("AAC") || has_token("M4A") {
        AudioCodec::Aac
    } else if has_token("OPUS") {
        AudioCodec::Opus
    } else if has_token("OGG") || has_token("VORBIS") {
        AudioCodec::Ogg
    } else {
        AudioCodec::Unknown
    };

    let source = if has_token("VINYL") || has_token("LP") {
        AudioSource::Vinyl
    } else if has_token("SACD") || has_token("DSD") {
        AudioSource::Sacd
    } else if has_token("CD")
        || has_token("CDDA")
        || has_token("CDRIP")
        || tokens
            .iter()
            .any(|t| t.starts_with("CD") && t.len() > 2 && t[2..].chars().all(|c| c.is_ascii_digit()))
    {
        AudioSource::Cd
    } else if has_token("WEB") || has_token("WEBRIP") || has_token("QOBUZ") || has_token("TIDAL") {
        AudioSource::Web
    } else if has_token("DVD") || has_token("DVDA") {
        AudioSource::Dvd
    } else {
        AudioSource::Unknown
    };

    let bit_depth = BIT_DEPTH_RE
        .get_or_init(|| Regex::new(r"(?i)\b(16|24|32)\s*-?\s*bits?\b").expect("bit depth regex"))
        .captures(raw)
        .and_then(|c| c.get(1)?.as_str().parse::<u8>().ok())
        .or_else(|| {
            if upper.contains("24-96")
                || upper.contains("24-48")
                || upper.contains("24-192")
                || upper.contains("24/96")
                || upper.contains("24/48")
                || upper.contains("24/192")
            {
                Some(24)
            } else if upper.contains("16-44") || upper.contains("16/44") {
                Some(16)
            } else {
                None
            }
        });

    let sample_rate_hz = SAMPLE_RATE_RE
        .get_or_init(|| {
            Regex::new(r"(?i)\b(44\.1|48|88\.2|96|176\.4|192)\s*k(?:hz)?\b")
                .expect("sample rate regex")
        })
        .captures(raw)
        .and_then(|c| match c.get(1)?.as_str() {
            "44.1" => Some(44_100),
            "48" => Some(48_000),
            "88.2" => Some(88_200),
            "96" => Some(96_000),
            "176.4" => Some(176_400),
            "192" => Some(192_000),
            _ => None,
        });

    let bitrate_kbps = BITRATE_RE
        .get_or_init(|| {
            Regex::new(r"(?i)\b(320|256|224|192|160|128)\s*(?:kbps|k)?\b")
                .expect("bitrate regex")
        })
        .captures(raw)
        .and_then(|c| c.get(1)?.as_str().parse::<u16>().ok())
        .filter(|_| !matches!(codec, AudioCodec::Flac | AudioCodec::Alac | AudioCodec::Wav));

    let vbr_preset = if has_token("V0") {
        Some("V0".to_string())
    } else if has_token("V2") {
        Some("V2".to_string())
    } else if has_token("CBR") {
        Some("CBR".to_string())
    } else if has_token("VBR") {
        Some("VBR".to_string())
    } else {
        None
    };

    let disc_number = DISC_RE
        .get_or_init(|| {
            Regex::new(r"(?i)\b(?:disc|cd|d)\s*0*(\d{1,2})\b").expect("disc regex")
        })
        .captures(raw)
        .and_then(|c| c.get(1)?.as_str().parse::<u32>().ok());

    let track_number = TRACK_RE
        .get_or_init(|| {
            Regex::new(r"(?i)(?:^|[\\/\s._-])(?:track\s*0*(\d{1,3})|(\d{2})\s*-\s*[^0-9])")
                .expect("track regex")
        })
        .captures(raw)
        .and_then(|c| {
            c.get(1)
                .or_else(|| c.get(2))
                .and_then(|m| m.as_str().parse::<u32>().ok())
        });

    let year = YEAR_RE
        .get_or_init(|| Regex::new(r"\b(19\d{2}|20\d{2})\b").expect("year regex"))
        .captures(raw)
        .and_then(|c| c.get(1)?.as_str().parse::<u16>().ok());

    let has_cue = has_token("CUE");
    let has_log = has_token("LOG");
    let is_lossless = matches!(
        codec,
        AudioCodec::Flac | AudioCodec::Alac | AudioCodec::Wav
    );

    AudioReleaseMeta {
        codec,
        bit_depth,
        sample_rate_hz,
        bitrate_kbps,
        vbr_preset,
        source,
        disc_number,
        track_number,
        has_cue,
        has_log,
        is_lossless,
        year,
    }
}

pub struct LidarrDomain;

impl LidarrDomain {
    pub fn parse_audio_release_meta(raw: &str) -> AudioReleaseMeta {
        parse_audio_release_meta(raw)
    }
}

impl ArrCatalogDomain for LidarrDomain {
    fn meta(&self) -> ArrModuleMeta {
        ArrEcosystemRegistry::all_metadata()
            .into_iter()
            .find(|m| m.id == ModuleId::MediaMusic)
            .expect("lidarr metadata registered")
    }

    fn build_search_queries(
        &self,
        item: &CatalogItem,
        node: Option<&CatalogNode>,
        ids: &[ExternalIdRef],
    ) -> Vec<SearchQuery> {
        let mb_id = ids
            .iter()
            .find(|e| {
                matches!(
                    e.scheme,
                    ExternalIdScheme::MusicBrainzReleaseGroup | ExternalIdScheme::MusicBrainzArtist
                )
            })
            .map(|e| e.value.clone());
        let text = match node {
            Some(album) => format!("{} {}", item.title, album.title),
            None => match item.year {
                Some(y) => format!("{} {y}", item.title),
                None => item.title.clone(),
            },
        };
        let mut q = SearchQuery {
            text: Some(text),
            kind: Some(MediaKind::Music),
            categories: vec![3000, 3010, 3040],
            ..Default::default()
        };
        if let Some(mb) = mb_id {
            q.text = Some(format!("{} {}", q.text.unwrap_or_default(), mb));
        }
        vec![q]
    }

    fn evaluate_candidate(
        &self,
        release_title: &str,
        profile: &str,
        _item: &CatalogItem,
    ) -> DomainScoreResult {
        let eff_profile = if profile == "default" {
            "lossless-flac"
        } else {
            profile
        };
        let eval = evaluate_release(release_title, &QualityProfile::preset(eff_profile));
        let mut reasons = eval.reject_reasons;
        if eval.parsed.is_lossless_audio {
            reasons.push("lossless audio verified".to_string());
        }
        for hit in eval.hits {
            reasons.push(format!("{}: {:+}", hit.name, hit.score));
        }
        DomainScoreResult {
            accepted: eval.accepted,
            total_score: eval.total_score,
            cutoff_met: eval.meets_cutoff,
            quality_label: eval.parsed.quality_label,
            reasons,
        }
    }

    fn plan_import_path(
        &self,
        item: &CatalogItem,
        node: Option<&CatalogNode>,
        source_path: &Path,
        _quality_label: &str,
    ) -> PathBuf {
        let artist = sanitize_path_segment(&item.title);
        let album_folder = match (node, item.year) {
            (Some(n), Some(y)) => format!("{} ({y})", sanitize_path_segment(&n.title)),
            (Some(n), None) => sanitize_path_segment(&n.title),
            (None, Some(y)) => format!("{artist} ({y})"),
            (None, None) => "Singles".to_string(),
        };
        let fname = source_path
            .file_name()
            .map(|f| f.to_string_lossy().to_string())
            .unwrap_or_else(|| "01 - Track.flac".to_string());
        item.root_path.join(&artist).join(album_folder).join(fname)
    }

    fn release_gate(&self, _item: &CatalogItem, _node: Option<&CatalogNode>) -> ReleaseGateStatus {
        ReleaseGateStatus::Available
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Utc;

    #[test]
    fn parses_hires_web_and_cd_lossless_audio_releases() {
        let web = parse_audio_release_meta(
            "Boards.of.Canada-Geogaddi-(2002)-WEB-24bit-96kHz-FLAC-GRP/03 - Gyroscope.flac",
        );
        assert_eq!(web.codec, AudioCodec::Flac);
        assert_eq!(web.source, AudioSource::Web);
        assert_eq!(web.bit_depth, Some(24));
        assert_eq!(web.sample_rate_hz, Some(96_000));
        assert_eq!(web.track_number, Some(3));
        assert_eq!(web.year, Some(2002));
        assert!(web.is_lossless);
        assert_eq!(web.bitrate_kbps, None);

        let cd = parse_audio_release_meta(
            "Pink.Floyd-The.Wall-(1979)-CD2-16bit-44.1kHz-FLAC-LOG-CUE-RiP",
        );
        assert_eq!(cd.codec, AudioCodec::Flac);
        assert_eq!(cd.source, AudioSource::Cd);
        assert_eq!(cd.bit_depth, Some(16));
        assert_eq!(cd.sample_rate_hz, Some(44_100));
        assert_eq!(cd.disc_number, Some(2));
        assert!(cd.has_log);
        assert!(cd.has_cue);
        assert!(cd.is_lossless);

        let vinyl = LidarrDomain::parse_audio_release_meta(
            "Daft.Punk-Discovery-(2001)-Vinyl-24bit-192kHz-FLAC",
        );
        assert_eq!(vinyl.source, AudioSource::Vinyl);
        assert_eq!(vinyl.bit_depth, Some(24));
        assert_eq!(vinyl.sample_rate_hz, Some(192_000));
    }

    #[test]
    fn parses_lossy_mp3_and_aac_releases() {
        let mp3 = parse_audio_release_meta("Artist-Album-2023-WEB-MP3-320kbps-V0/Disc 1/07 - Song.mp3");
        assert_eq!(mp3.codec, AudioCodec::Mp3);
        assert_eq!(mp3.bitrate_kbps, Some(320));
        assert_eq!(mp3.vbr_preset.as_deref(), Some("V0"));
        assert_eq!(mp3.disc_number, Some(1));
        assert_eq!(mp3.track_number, Some(7));
        assert!(!mp3.is_lossless);

        let aac = parse_audio_release_meta("Artist-Single-2024-WEB-AAC-256-GRP");
        assert_eq!(aac.codec, AudioCodec::Aac);
        assert_eq!(aac.bitrate_kbps, Some(256));
        assert_eq!(aac.source, AudioSource::Web);
        assert!(!aac.is_lossless);
    }

    #[test]
    fn lidarr_domain_builds_musicbrainz_queries_and_import_paths() {
        let now = Utc::now();
        let item = CatalogItem {
            id: "mus-1".into(),
            kind: MediaKind::Music,
            title: "Boards of Canada".into(),
            year: Some(2002),
            external_id: None,
            monitored: true,
            quality_profile: "default".into(),
            root_path: PathBuf::from("/music"),
            status: "wanted".into(),
            metadata_json: serde_json::json!({}),
            created_at: now,
            updated_at: now,
        };
        let queries = LidarrDomain.build_search_queries(
            &item,
            None,
            &[ExternalIdRef {
                catalog_item_id: item.id.clone(),
                scheme: ExternalIdScheme::MusicBrainzArtist,
                value: "69158f97-4c07-4c4e-baf8-4e4ab1ed666e".into(),
            }],
        );
        assert_eq!(queries.len(), 1);
        assert!(queries[0]
            .text
            .as_deref()
            .unwrap()
            .contains("69158f97-4c07-4c4e-baf8-4e4ab1ed666e"));
        let path = LidarrDomain.plan_import_path(
            &item,
            None,
            Path::new("/tmp/01 - Music Is Math.flac"),
            "FLAC-24bit",
        );
        assert_eq!(
            path,
            PathBuf::from("/music/Boards of Canada/Boards of Canada (2002)/01 - Music Is Math.flac")
        );
    }
}
