use encoding_rs::{
    Encoding, EUC_KR, GBK, SHIFT_JIS, UTF_16BE, UTF_16LE, WINDOWS_1250, WINDOWS_1251, WINDOWS_1252,
    WINDOWS_1253, WINDOWS_1254, WINDOWS_1255, WINDOWS_1256,
};
use monarr_core::{
    mediainfo_fingerprint, MediaInfoSummary, MediaSubtitleTrack, MonarrError, Result,
};
use monarr_db::rusqlite::{params, OptionalExtension};
use monarr_db::Database;
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::UNIX_EPOCH;

/// Maximum permitted size for a sidecar subtitle file (4 MiB).
pub const MAX_SUBTITLE_BYTES: usize = 4 * 1024 * 1024;
const MKV_PROBE_CAP_BYTES: usize = 1024 * 1024;
const MP4_MOOV_CAP_BYTES: usize = 2 * 1024 * 1024;

static TMP_COUNTER: AtomicU64 = AtomicU64::new(1);

/// Supported sidecar subtitle container formats for direct WebVTT serving.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SubtitleFormat {
    Vtt,
    Srt,
}

impl SubtitleFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Vtt => "vtt",
            Self::Srt => "srt",
        }
    }
}

/// Full set of allowlisted sidecar subtitle extensions managed by Monarr/Bazarr.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SidecarSubtitleFormat {
    Srt,
    Ass,
    Ssa,
    Vtt,
    Sub,
    Idx,
}

impl SidecarSubtitleFormat {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Srt => "srt",
            Self::Ass => "ass",
            Self::Ssa => "ssa",
            Self::Vtt => "vtt",
            Self::Sub => "sub",
            Self::Idx => "idx",
        }
    }

    pub fn parse_extension(ext: &str) -> Option<Self> {
        match ext
            .trim()
            .trim_start_matches('.')
            .to_ascii_lowercase()
            .as_str()
        {
            "srt" => Some(Self::Srt),
            "ass" => Some(Self::Ass),
            "ssa" => Some(Self::Ssa),
            "vtt" => Some(Self::Vtt),
            "sub" => Some(Self::Sub),
            "idx" => Some(Self::Idx),
            _ => None,
        }
    }
}

/// Discovered sidecar subtitle track associated with a media file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubtitleTrack {
    pub index: usize,
    pub language: Option<String>,
    pub format: SubtitleFormat,
    #[serde(skip)]
    pub path: PathBuf,
}

/// Rich parsed sidecar metadata across `.srt`, `.ass`, `.ssa`, `.vtt`, `.sub`, `.idx`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ParsedSidecarMetadata {
    pub language: Option<String>,
    pub format: SidecarSubtitleFormat,
    pub forced: bool,
    pub hearing_impaired: bool,
    pub default: bool,
    pub path: PathBuf,
}

/// Public API metadata for a discovered subtitle track.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubtitleTrackInfo {
    pub index: usize,
    pub language: Option<String>,
    pub format: SubtitleFormat,
    pub url: String,
}

/// Result of resolving embedded subtitle tracks via `0020` `media_file_details` cache or pure-Rust container probe.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct EmbeddedProbeResult {
    /// Audio from the same fingerprint-matched probe as the subtitle tracks.
    #[serde(default)]
    pub audio_languages: Vec<String>,
    #[serde(default)]
    pub audio_verified: bool,
    pub tracks: Vec<MediaSubtitleTrack>,
    pub cache_hit: bool,
    pub probe_source: String,
    pub fingerprint: Option<String>,
}

/// Result of decoding raw subtitle bytes into normalized UTF-8 text.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DecodedSubtitle {
    pub content: String,
    pub detected_encoding: String,
}

const SUBTITLE_MODIFIERS: &[&str] = &[
    "forced", "sdh", "cc", "hi", "default", "signs", "songs", "full",
];

fn is_modifier_token(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    SUBTITLE_MODIFIERS.contains(&lower.as_str())
}

/// Normalize language tags to ISO 639-1 where available. Preserve detected
/// three-letter codes even when the compact label catalog lacks a name.
pub fn normalize_lang_code(raw: &str) -> String {
    crate::subtitle_languages::normalize_tag(raw).unwrap_or_else(|| "und".to_owned())
}

fn parse_subtitle_suffix(suffix: &str) -> Option<(Option<String>, bool, bool, bool)> {
    if suffix.is_empty() {
        return Some((None, false, false, false));
    }
    let trimmed = suffix.strip_prefix('.')?;
    // "hi" alone is Hindi. With an explicit language (in either order) it
    // denotes hearing-impaired captions. "hin" is always a language code.
    let has_language = trimmed.split('.').any(|s| !is_modifier_token(s));
    let mut lang: Option<String> = None;
    let mut forced = false;
    let mut hearing_impaired = false;
    let mut default = false;
    for tok in trimmed.split('.') {
        match tok.to_ascii_lowercase().as_str() {
            "forced" => forced = true,
            "hi" if !has_language && lang.is_none() => lang = Some("hi".to_owned()),
            "sdh" | "hi" | "cc" => hearing_impaired = true,
            "default" => default = true,
            "signs" | "songs" | "full" => {}
            _ => {
                if tok.trim() != tok {
                    return None;
                }
                let code = crate::subtitle_languages::normalize_tag(tok)?;
                if matches!(code.as_str(), "und" | "mul" | "zxx" | "mis") {
                    continue;
                }
                if lang.as_ref().is_some_and(|first| first != &code) {
                    return None;
                }
                lang = Some(code);
            }
        }
    }
    Some((lang, forced, hearing_impaired, default))
}

/// Build a canonical Plex/Jellyfin/Bazarr sidecar filename:
/// - `{video_stem}.{lang}.{ext}`
/// - `{video_stem}.{lang}.forced.{ext}`
/// - `{video_stem}.{lang}.sdh.{ext}`
/// - `{video_stem}.{lang}.sdh.forced.{ext}`
pub fn canonical_sidecar_filename(
    video_stem: &str,
    lang: &str,
    forced: bool,
    hearing_impaired: bool,
    ext: &str,
) -> String {
    let norm_lang = normalize_lang_code(lang);
    let clean_ext = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    let ext_final = if SidecarSubtitleFormat::parse_extension(&clean_ext).is_some() {
        clean_ext
    } else {
        "srt".to_string()
    };
    let mut out = format!("{video_stem}.{norm_lang}");
    if hearing_impaired {
        out.push_str(".sdh");
    }
    if forced {
        out.push_str(".forced");
    }
    out.push('.');
    out.push_str(&ext_final);
    out
}

/// Parse a sidecar filename relative to `video_stem`, returning language, format, and flags.
pub fn parse_sidecar_filename(video_stem: &str, file_name: &str) -> Option<ParsedSidecarMetadata> {
    let path = Path::new(file_name);
    let ext = path.extension().and_then(|e| e.to_str())?;
    let format = SidecarSubtitleFormat::parse_extension(ext)?;
    let cand_stem = path.file_stem().and_then(|s| s.to_str())?;
    let suffix = cand_stem.strip_prefix(video_stem)?;
    let (language, forced, hearing_impaired, default) = parse_subtitle_suffix(suffix)?;
    Some(ParsedSidecarMetadata {
        language,
        format,
        forced,
        hearing_impaired,
        default,
        path: path.to_path_buf(),
    })
}

/// Discover sidecar `.vtt` and `.srt` subtitle files alongside `media_path`.
///
/// Matches files in the same directory whose stem equals `media_path`'s stem or
/// extends it with `.{lang}` / `.{modifier}` suffixes (e.g. `Movie.en.vtt`,
/// `Movie.eng.forced.srt`, `Movie.srt`). Tracks are sorted deterministically.
pub fn discover_subtitles(media_path: &Path) -> Vec<SubtitleTrack> {
    let all = discover_all_sidecars(media_path);
    let mut filtered: Vec<(Option<String>, SubtitleFormat, String, PathBuf)> = all
        .into_iter()
        .filter_map(|m| {
            let fmt = match m.format {
                SidecarSubtitleFormat::Vtt => SubtitleFormat::Vtt,
                SidecarSubtitleFormat::Srt => SubtitleFormat::Srt,
                _ => return None,
            };
            let fname = m
                .path
                .file_name()
                .and_then(|n| n.to_str())
                .unwrap_or_default()
                .to_string();
            Some((m.language, fmt, fname, m.path))
        })
        .collect();

    filtered.sort_by(|a, b| {
        a.0.as_deref()
            .unwrap_or("")
            .cmp(b.0.as_deref().unwrap_or(""))
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });

    filtered
        .into_iter()
        .enumerate()
        .map(|(index, (language, format, _fname, path))| SubtitleTrack {
            index,
            language,
            format,
            path,
        })
        .collect()
}

fn is_video_extension(ext: &str, media_ext: Option<&str>) -> bool {
    let lower = ext.trim().trim_start_matches('.').to_ascii_lowercase();
    if let Some(m_ext) = media_ext {
        if lower == m_ext.trim().trim_start_matches('.').to_ascii_lowercase() {
            return true;
        }
    }
    matches!(
        lower.as_str(),
        "mkv"
            | "mp4"
            | "m4v"
            | "avi"
            | "mov"
            | "wmv"
            | "flv"
            | "webm"
            | "mpg"
            | "mpeg"
            | "ts"
            | "m2ts"
            | "mts"
            | "vob"
            | "ogv"
            | "3gp"
            | "divx"
            | "asf"
            | "rmvb"
    )
}

fn stem_owns_candidate(owner_stem: &str, candidate_stem: &str) -> bool {
    candidate_stem == owner_stem
        || (candidate_stem.len() > owner_stem.len()
            && candidate_stem.starts_with(owner_stem)
            && candidate_stem.as_bytes().get(owner_stem.len()) == Some(&b'.'))
}

/// Discover all allowlisted sidecar subtitles (`.srt`, `.ass`, `.ssa`, `.vtt`, `.sub`, `.idx`)
/// alongside `media_path`.
pub fn discover_all_sidecars(media_path: &Path) -> Vec<ParsedSidecarMetadata> {
    let parent = sidecar_parent(media_path);
    find_sidecars(media_path, parent, directory_names(parent))
}

fn sidecar_parent(path: &Path) -> &Path {
    path.parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."))
}

fn directory_names(parent: &Path) -> impl Iterator<Item = String> {
    std::fs::read_dir(parent)
        .into_iter()
        .flatten()
        .filter_map(|entry| entry.ok()?.file_name().into_string().ok())
}

/// A single request visits media files in path order. Keep only the current
/// directory and use the same ownership and symlink checks as a fresh scan.
#[cfg(feature = "subtitles")]
#[derive(Default)]
pub(crate) struct SidecarListing {
    directory: PathBuf,
    names: Vec<String>,
}

#[cfg(feature = "subtitles")]
impl SidecarListing {
    pub(crate) fn discover(&mut self, media_path: &Path) -> Vec<ParsedSidecarMetadata> {
        let parent = sidecar_parent(media_path);
        if parent != self.directory {
            self.directory = parent.to_owned();
            self.names = directory_names(parent).collect();
            self.names.sort_unstable();
        }
        let Some(stem) = media_path.file_stem().and_then(|s| s.to_str()) else {
            return Vec::new();
        };
        let prefix = format!("{stem}.");
        let first = self.names.partition_point(|name| name < &prefix);
        let matching = self.names[first..]
            .iter()
            .take_while(|name| name.starts_with(&prefix));
        find_sidecars(media_path, parent, matching)
    }
}

fn find_sidecars(
    media_path: &Path,
    parent: &Path,
    names: impl IntoIterator<Item = impl AsRef<str>>,
) -> Vec<ParsedSidecarMetadata> {
    let Some(media_stem) = media_path.file_stem().and_then(|s| s.to_str()) else {
        return Vec::new();
    };
    let Some(media_fname) = media_path.file_name().and_then(|n| n.to_str()) else {
        return Vec::new();
    };
    match std::fs::symlink_metadata(media_path) {
        Ok(lmeta) if !lmeta.file_type().is_file() => return Vec::new(),
        Err(e) if e.kind() != std::io::ErrorKind::NotFound => return Vec::new(),
        _ => {}
    }
    let media_ext = media_path.extension().and_then(|e| e.to_str());
    let mut candidates = Vec::new();
    let mut longer_video_stems = Vec::new();
    for name in names {
        let fname = name.as_ref();
        let fname_path = Path::new(fname);
        let is_video_ext = fname_path
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|ext| is_video_extension(ext, media_ext));
        let video_stem = if is_video_ext {
            fname_path
                .file_stem()
                .and_then(|s| s.to_str())
                .filter(|stem| {
                    (fname != media_fname && *stem == media_stem)
                        || (*stem != media_stem && stem_owns_candidate(media_stem, stem))
                })
        } else {
            None
        };
        let parsed_sidecar = parse_sidecar_filename(media_stem, fname);

        if video_stem.is_none() && parsed_sidecar.is_none() {
            continue;
        }

        let path = parent.join(fname);
        let Ok(lmeta) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        let ftype = lmeta.file_type();

        if let Some(stem) = video_stem {
            if ftype.is_file() || ftype.is_symlink() {
                if fname != media_fname && stem == media_stem {
                    // Fail closed when multiple videos in the same directory share this stem.
                    return Vec::new();
                }
                if stem != media_stem && stem_owns_candidate(media_stem, stem) {
                    longer_video_stems.push(stem.to_string());
                }
            }
        }

        if ftype.is_file() {
            if let Some(mut meta) = parsed_sidecar {
                meta.path = path;
                candidates.push(meta);
            }
        }
    }

    if !longer_video_stems.is_empty() {
        candidates.retain(|meta| {
            let Some(cand_stem) = meta.path.file_stem().and_then(|s| s.to_str()) else {
                return false;
            };
            !longer_video_stems
                .iter()
                .any(|other_stem| stem_owns_candidate(other_stem, cand_stem))
        });
    }
    candidates.sort_by(|a, b| {
        a.language
            .as_deref()
            .unwrap_or("")
            .cmp(b.language.as_deref().unwrap_or(""))
            .then_with(|| a.format.cmp(&b.format))
            .then_with(|| a.path.cmp(&b.path))
    });
    candidates
}

/// Read a subtitle file enforcing the `MAX_SUBTITLE_BYTES` (4 MiB) memory cap,
/// decoding via BOM / UTF-8 / `encoding_rs` fallback.
pub fn read_subtitle_bounded(path: &Path) -> Result<String> {
    let buf = read_subtitle_bytes_bounded(path)?;
    Ok(decode_subtitle_bytes_to_utf8(&buf, None)?.content)
}

pub(crate) fn read_subtitle_bytes_bounded(path: &Path) -> Result<Vec<u8>> {
    let lmeta = std::fs::symlink_metadata(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            MonarrError::NotFound(format!("subtitle '{}' missing on disk", path.display()))
        } else {
            MonarrError::Io(e)
        }
    })?;
    if !lmeta.file_type().is_file() {
        return Err(MonarrError::Policy(format!(
            "subtitle '{}' must be a regular file",
            path.display()
        )));
    }

    let file = File::open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            MonarrError::NotFound(format!("subtitle '{}' missing on disk", path.display()))
        } else {
            MonarrError::Io(e)
        }
    })?;
    let meta = file.metadata()?;
    if !meta.is_file() {
        return Err(MonarrError::Policy(format!(
            "subtitle '{}' must be a regular file",
            path.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if lmeta.dev() != meta.dev() || lmeta.ino() != meta.ino() {
            return Err(MonarrError::Policy(format!(
                "subtitle '{}' resolved through symlink or changed during open",
                path.display()
            )));
        }
    }
    if meta.len() > MAX_SUBTITLE_BYTES as u64 {
        return Err(MonarrError::Policy(format!(
            "subtitle file '{}' exceeds {} byte limit",
            path.display(),
            MAX_SUBTITLE_BYTES
        )));
    }

    let mut buf = Vec::with_capacity((meta.len() as usize).min(MAX_SUBTITLE_BYTES));
    let mut limited = file.take((MAX_SUBTITLE_BYTES + 1) as u64);
    limited.read_to_end(&mut buf)?;

    if buf.len() > MAX_SUBTITLE_BYTES {
        return Err(MonarrError::Policy(format!(
            "subtitle file '{}' exceeds {} byte limit",
            path.display(),
            MAX_SUBTITLE_BYTES
        )));
    }

    Ok(buf)
}

fn fallback_encoding_for_lang(lang_hint: Option<&str>) -> &'static Encoding {
    let norm = lang_hint.map(normalize_lang_code).unwrap_or_default();
    match norm.as_str() {
        "ja" => SHIFT_JIS,
        "ko" => EUC_KR,
        "zh" => GBK,
        "ru" | "uk" | "bg" | "sr" | "be" => WINDOWS_1251,
        "pl" | "cs" | "hu" | "ro" | "sk" | "hr" | "sl" => WINDOWS_1250,
        "el" => WINDOWS_1253,
        "tr" => WINDOWS_1254,
        "he" => WINDOWS_1255,
        "ar" | "fa" => WINDOWS_1256,
        _ => WINDOWS_1252,
    }
}

/// Detect character encoding (BOM -> strict UTF-8 -> `encoding_rs` language fallback) and normalize to UTF-8.
pub fn decode_subtitle_bytes_to_utf8(
    bytes: &[u8],
    lang_hint: Option<&str>,
) -> Result<DecodedSubtitle> {
    if bytes.len() > MAX_SUBTITLE_BYTES {
        return Err(MonarrError::Policy(format!(
            "subtitle payload exceeds {MAX_SUBTITLE_BYTES} byte limit"
        )));
    }
    if bytes.is_empty() {
        return Err(MonarrError::Parse("empty subtitle payload".into()));
    }

    let (raw_text, encoding_name) = if let Some(rest) = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]) {
        let (cow, _, _) = encoding_rs::UTF_8.decode(rest);
        (cow.into_owned(), "utf-8-bom".to_string())
    } else if bytes.starts_with(&[0xFF, 0xFE]) {
        let (cow, _, _) = UTF_16LE.decode(&bytes[2..]);
        (cow.into_owned(), "utf-16le".to_string())
    } else if bytes.starts_with(&[0xFE, 0xFF]) {
        let (cow, _, _) = UTF_16BE.decode(&bytes[2..]);
        (cow.into_owned(), "utf-16be".to_string())
    } else if let Ok(s) = std::str::from_utf8(bytes) {
        (s.to_string(), "utf-8".to_string())
    } else {
        // Heuristic for BOM-less UTF-16LE/BE (high concentration of NUL bytes at odd/even positions).
        let odd_nuls = bytes.iter().skip(1).step_by(2).filter(|&&b| b == 0).count();
        let even_nuls = bytes.iter().step_by(2).filter(|&&b| b == 0).count();
        let threshold = (bytes.len() / 6).max(4);
        if odd_nuls >= threshold && even_nuls < odd_nuls / 3 {
            let (cow, _, _) = UTF_16LE.decode(bytes);
            (cow.into_owned(), "utf-16le-nobom".to_string())
        } else if even_nuls >= threshold && odd_nuls < even_nuls / 3 {
            let (cow, _, _) = UTF_16BE.decode(bytes);
            (cow.into_owned(), "utf-16be-nobom".to_string())
        } else {
            let enc = fallback_encoding_for_lang(lang_hint);
            let (cow, used_enc, _) = enc.decode(bytes);
            (cow.into_owned(), used_enc.name().to_ascii_lowercase())
        }
    };

    let cleaned = raw_text
        .strip_prefix('\u{feff}')
        .unwrap_or(&raw_text)
        .replace('\0', "")
        .replace("\r\n", "\n")
        .replace('\r', "\n");

    Ok(DecodedSubtitle {
        content: cleaned,
        detected_encoding: encoding_name,
    })
}

pub(crate) fn validate_subtitle_envelope(content: &str) -> Result<()> {
    let trimmed = content.trim();
    if trimmed.is_empty() {
        return Err(MonarrError::Parse("subtitle content is empty".into()));
    }
    let head_lower: String = trimmed
        .chars()
        .take(512)
        .collect::<String>()
        .to_ascii_lowercase();
    if head_lower.contains("<!doctype html")
        || head_lower.contains("<html")
        || head_lower.contains("<head>")
        || head_lower.contains("<body")
    {
        return Err(MonarrError::Parse(
            "subtitle payload is an HTML error page, rejecting".into(),
        ));
    }

    Ok(())
}

/// Validate that decoded subtitle content actually looks like a subtitle (never HTML error pages).
pub fn validate_subtitle_content(content: &str, format: SidecarSubtitleFormat) -> Result<()> {
    validate_subtitle_envelope(content)?;
    let trimmed = content.trim();
    match format {
        SidecarSubtitleFormat::Srt => {
            let has_cue = trimmed
                .lines()
                .any(|line| try_convert_srt_timing_line(line.trim()).is_some());
            if !has_cue {
                return Err(MonarrError::Parse(
                    "SRT payload contains zero valid cue timestamps".into(),
                ));
            }
        }
        SidecarSubtitleFormat::Vtt => {
            let has_cue = trimmed.lines().any(|line| is_vtt_timing_line(line.trim()));
            if !has_cue {
                return Err(MonarrError::Parse(
                    "VTT payload contains zero valid cue timestamps".into(),
                ));
            }
        }
        SidecarSubtitleFormat::Ass | SidecarSubtitleFormat::Ssa => {
            if !trimmed.contains("[Events]") && !trimmed.contains("Dialogue:") {
                return Err(MonarrError::Parse(
                    "ASS/SSA payload missing [Events] or Dialogue lines".into(),
                ));
            }
        }
        SidecarSubtitleFormat::Sub => {
            if !is_text_sub_content(trimmed) {
                return Err(MonarrError::Parse(
                    "SUB payload is binary or lacks recognizable text subtitle cues".into(),
                ));
            }
        }
        SidecarSubtitleFormat::Idx => {
            if trimmed
                .chars()
                .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
            {
                return Err(MonarrError::Parse(
                    "IDX payload contains unexpected binary control bytes".into(),
                ));
            }
        }
    }

    Ok(())
}

/// Read a discovered subtitle track and return it formatted as WebVTT.
pub fn load_subtitle_as_vtt(track: &SubtitleTrack) -> Result<String> {
    let raw = read_subtitle_bounded(&track.path)?;
    match track.format {
        SubtitleFormat::Vtt => {
            let normalized = raw.replace("\r\n", "\n").replace('\r', "\n");
            if normalized.trim_start().starts_with("WEBVTT") {
                Ok(normalized)
            } else {
                Ok(format!("WEBVTT\n\n{normalized}"))
            }
        }
        SubtitleFormat::Srt => Ok(srt_to_webvtt(&raw)),
    }
}

fn is_vtt_timestamp_token(token: &str) -> bool {
    let Some((time_part, ms)) = token.split_once('.') else {
        return false;
    };
    if ms.len() != 3 || !ms.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let parts: Vec<&str> = time_part.split(':').collect();
    match parts.as_slice() {
        [mm, ss] => {
            mm.len() == 2
                && ss.len() == 2
                && mm.bytes().all(|b| b.is_ascii_digit())
                && ss.bytes().all(|b| b.is_ascii_digit())
                && mm.parse::<u8>().is_ok_and(|v| v < 60)
                && ss.parse::<u8>().is_ok_and(|v| v < 60)
        }
        [hh, mm, ss] => {
            hh.len() >= 2
                && mm.len() == 2
                && ss.len() == 2
                && hh.bytes().all(|b| b.is_ascii_digit())
                && mm.bytes().all(|b| b.is_ascii_digit())
                && ss.bytes().all(|b| b.is_ascii_digit())
                && mm.parse::<u8>().is_ok_and(|v| v < 60)
                && ss.parse::<u8>().is_ok_and(|v| v < 60)
        }
        _ => false,
    }
}

fn is_vtt_timing_line(line: &str) -> bool {
    let Some((left, right_all)) = line.split_once("-->") else {
        return false;
    };
    if right_all.contains("-->") {
        return false;
    }
    let start_tok = left.trim();
    let Some(end_tok) = right_all.split_whitespace().next() else {
        return false;
    };
    is_vtt_timestamp_token(start_tok) && is_vtt_timestamp_token(end_tok)
}

fn is_text_sub_content(content: &str) -> bool {
    if content
        .chars()
        .any(|c| c.is_control() && !matches!(c, '\n' | '\r' | '\t'))
    {
        return false;
    }
    // MicroDVD (`{start}{end}text`) or SubViewer (`HH:MM:SS.cc,HH:MM:SS.cc`).
    content.lines().any(|raw| {
        let line = raw.trim();
        if let Some(rest) = line.strip_prefix('{') {
            if let Some((a, after_a)) = rest.split_once('}') {
                if !a.is_empty() && a.bytes().all(|b| b.is_ascii_digit()) {
                    if let Some(rest_b) = after_a.strip_prefix('{') {
                        if let Some((b, _)) = rest_b.split_once('}') {
                            return !b.is_empty() && b.bytes().all(|c| c.is_ascii_digit());
                        }
                    }
                }
            }
        }
        if let Some((left, right)) = line.split_once(',') {
            let is_sv = |tok: &str| {
                let Some((hms, frac)) = tok.trim().split_once('.') else {
                    return false;
                };
                let parts: Vec<&str> = hms.split(':').collect();
                parts.len() == 3
                    && parts
                        .iter()
                        .all(|p| p.len() == 2 && p.bytes().all(|b| b.is_ascii_digit()))
                    && (2..=3).contains(&frac.len())
                    && frac.bytes().all(|b| b.is_ascii_digit())
            };
            if is_sv(left) && is_sv(right) {
                return true;
            }
        }
        false
    })
}

fn is_srt_timestamp_token(token: &str) -> bool {
    let Some((hms, ms)) = token.split_once(',').or_else(|| token.split_once('.')) else {
        return false;
    };
    if ms.is_empty() || ms.len() > 3 || !ms.bytes().all(|b| b.is_ascii_digit()) {
        return false;
    }
    let parts: Vec<&str> = hms.split(':').collect();
    if parts.len() != 3 {
        return false;
    }
    (1..=2).contains(&parts[0].len())
        && parts[0].bytes().all(|b| b.is_ascii_digit())
        && parts[1].len() == 2
        && parts[1].bytes().all(|b| b.is_ascii_digit())
        && parts[2].len() == 2
        && parts[2].bytes().all(|b| b.is_ascii_digit())
}

fn convert_timestamp_token(token: &str) -> String {
    if let Some((hms, ms)) = token.split_once(',').or_else(|| token.split_once('.')) {
        let padded_hms = if let Some((h, rest)) = hms.split_once(':') {
            if h.len() == 1 {
                format!("0{h}:{rest}")
            } else {
                hms.to_string()
            }
        } else {
            hms.to_string()
        };
        format!("{padded_hms}.{ms:0<3}")
    } else {
        token.to_string()
    }
}

pub fn parse_srt_timestamp_ms(token: &str) -> Option<i64> {
    let (hms, ms_str) = token
        .trim()
        .split_once(',')
        .or_else(|| token.trim().split_once('.'))?;
    if !is_srt_timestamp_token(token.trim()) {
        return None;
    }
    let mut parts = hms.split(':');
    let h: i64 = parts.next()?.parse().ok()?;
    let m: i64 = parts.next()?.parse().ok()?;
    let s: i64 = parts.next()?.parse().ok()?;
    let padded_ms = format!("{ms_str:0<3}");
    let ms: i64 = padded_ms[..3].parse().ok()?;
    Some(((h * 3600) + (m * 60) + s) * 1000 + ms)
}

pub fn format_srt_timestamp_ms(total_ms: i64) -> String {
    let clamped = total_ms.max(0);
    let h = clamped / 3_600_000;
    let m = (clamped % 3_600_000) / 60_000;
    let s = (clamped % 60_000) / 1_000;
    let ms = clamped % 1_000;
    format!("{h:02}:{m:02}:{s:02},{ms:03}")
}

fn try_convert_srt_timing_line(line: &str) -> Option<String> {
    let (left, right_all) = line.split_once("-->")?;
    let start_tok = left.trim();
    let right_trimmed = right_all.trim_start();
    let mut split_end = right_trimmed.splitn(2, char::is_whitespace);
    let end_tok = split_end.next()?;
    let trailing = split_end.next().unwrap_or("");

    if !is_srt_timestamp_token(start_tok) || !is_srt_timestamp_token(end_tok) {
        return None;
    }

    let start_vtt = convert_timestamp_token(start_tok);
    let end_vtt = convert_timestamp_token(end_tok);
    if trailing.trim().is_empty() {
        Some(format!("{start_vtt} --> {end_vtt}"))
    } else {
        Some(format!("{start_vtt} --> {end_vtt} {}", trailing.trim()))
    }
}

/// Convert SubRip (`.srt`) subtitle content into WebVTT (`WEBVTT\n\n...`).
///
/// Only cue timestamp commas (`HH:MM:SS,mmm`) are converted to dots; commas in cue
/// text are preserved verbatim.
pub fn srt_to_webvtt(srt: &str) -> String {
    let stripped = srt.strip_prefix('\u{feff}').unwrap_or(srt);
    let normalized = stripped.replace("\r\n", "\n").replace('\r', "\n");
    let lines: Vec<&str> = normalized.split('\n').collect();

    let mut out = String::from("WEBVTT\n\n");
    let mut i = 0;
    let mut at_block_start = true;
    let mut in_cue_body = false;

    while i < lines.len() {
        let line = lines[i];
        let trimmed = line.trim();

        if trimmed.is_empty() {
            if !at_block_start {
                out.push('\n');
                at_block_start = true;
                in_cue_body = false;
            }
            i += 1;
            continue;
        }

        if at_block_start
            && trimmed.bytes().all(|b| b.is_ascii_digit())
            && i + 1 < lines.len()
            && try_convert_srt_timing_line(lines[i + 1].trim()).is_some()
        {
            // Skip numeric SRT cue index immediately preceding a timing line.
            i += 1;
            continue;
        }

        if !in_cue_body {
            if let Some(vtt_timing) = try_convert_srt_timing_line(trimmed) {
                out.push_str(&vtt_timing);
                out.push('\n');
                at_block_start = false;
                in_cue_body = true;
                i += 1;
                continue;
            }
        }

        out.push_str(line);
        out.push('\n');
        at_block_start = false;
        in_cue_body = true;
        i += 1;
    }

    while out.ends_with("\n\n\n") {
        out.pop();
    }
    out
}

/// Parsed SRT cue used by sync, retiming, and SDH/OCR repair pipelines.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SrtCue {
    pub index: usize,
    pub start_ms: i64,
    pub end_ms: i64,
    pub trailing: String,
    pub lines: Vec<String>,
}

/// Parse SRT text into structured cues.
pub fn parse_srt_cues(srt: &str) -> Vec<SrtCue> {
    let normalized = srt
        .strip_prefix('\u{feff}')
        .unwrap_or(srt)
        .replace("\r\n", "\n")
        .replace('\r', "\n");

    let mut cues = Vec::new();
    let mut blocks: Vec<Vec<&str>> = Vec::new();
    let mut cur: Vec<&str> = Vec::new();
    for line in normalized.lines() {
        let trimmed_end = line.trim_end();
        if trimmed_end.trim().is_empty() {
            if !cur.is_empty() {
                blocks.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(trimmed_end);
        }
    }
    if !cur.is_empty() {
        blocks.push(cur);
    }
    for raw_lines in blocks {
        if raw_lines.is_empty() {
            continue;
        }
        let mut cursor = 0usize;
        if raw_lines[0].trim().bytes().all(|b| b.is_ascii_digit()) && raw_lines.len() >= 2 {
            cursor = 1;
        }
        let Some((left, right_all)) = raw_lines[cursor].split_once("-->") else {
            continue;
        };
        let Some(start_ms) = parse_srt_timestamp_ms(left.trim()) else {
            continue;
        };
        let right_trimmed = right_all.trim_start();
        let mut split_end = right_trimmed.splitn(2, char::is_whitespace);
        let Some(end_tok) = split_end.next() else {
            continue;
        };
        let Some(end_ms) = parse_srt_timestamp_ms(end_tok) else {
            continue;
        };
        let trailing = split_end.next().unwrap_or("").trim().to_string();
        let text_lines = raw_lines[cursor + 1..]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        cues.push(SrtCue {
            index: cues.len() + 1,
            start_ms,
            end_ms: end_ms.max(start_ms),
            trailing,
            lines: text_lines,
        });
    }
    cues
}

/// Serialize structured SRT cues back into canonical numbered SRT text.
pub fn format_srt_cues(cues: &[SrtCue]) -> String {
    let mut out = String::new();
    let mut num = 0usize;
    for cue in cues {
        if cue.lines.is_empty() {
            continue;
        }
        if !out.is_empty() {
            out.push('\n');
        }
        num += 1;
        out.push_str(&num.to_string());
        out.push('\n');
        out.push_str(&format_srt_timestamp_ms(cue.start_ms));
        out.push_str(" --> ");
        out.push_str(&format_srt_timestamp_ms(cue.end_ms));
        if !cue.trailing.is_empty() {
            out.push(' ');
            out.push_str(&cue.trailing);
        }
        out.push('\n');
        for line in &cue.lines {
            out.push_str(line);
            out.push('\n');
        }
    }
    out
}

/// Shift all SRT cue timestamps by `offset_ms` (clamped at 0 ms).
pub fn shift_srt_timestamps(srt: &str, offset_ms: i64) -> String {
    let mut cues = parse_srt_cues(srt);
    if cues.is_empty() {
        return srt.to_string();
    }
    for cue in &mut cues {
        cue.start_ms = cue.start_ms.saturating_add(offset_ms).max(0);
        cue.end_ms = cue.end_ms.saturating_add(offset_ms).max(cue.start_ms);
    }
    format_srt_cues(&cues)
}

/// Retime SRT cue timestamps from `src_fps` to `dst_fps` (e.g. `23.976` -> `25.0`).
pub fn retime_srt_fps(srt: &str, src_fps: f64, dst_fps: f64) -> Result<String> {
    if !src_fps.is_finite() || !dst_fps.is_finite() || src_fps <= 0.0 || dst_fps <= 0.0 {
        return Err(MonarrError::Parse(
            "source and destination FPS must be positive finite numbers".into(),
        ));
    }
    let ratio = src_fps / dst_fps;
    let mut cues = parse_srt_cues(srt);
    if cues.is_empty() {
        return Err(MonarrError::Parse(
            "no valid SRT cues found to retime".into(),
        ));
    }
    for cue in &mut cues {
        cue.start_ms = ((cue.start_ms as f64) * ratio).round().max(0.0) as i64;
        cue.end_ms = ((cue.end_ms as f64) * ratio)
            .round()
            .max(cue.start_ms as f64) as i64;
    }
    Ok(format_srt_cues(&cues))
}

fn strip_bracket_pairs(input: &str, open: char, close: char) -> String {
    let mut out = String::with_capacity(input.len());
    let mut depth = 0usize;
    for ch in input.chars() {
        if ch == open {
            depth += 1;
        } else if ch == close && depth > 0 {
            depth -= 1;
        } else if depth == 0 {
            out.push(ch);
        }
    }
    out
}

fn strip_speaker_prefix(line: &str) -> String {
    let trimmed = line.trim();
    let (has_dash, rest) = if let Some(after_dash) = trimmed.strip_prefix("- ") {
        (true, after_dash.trim_start())
    } else if let Some(after_dash) = trimmed.strip_prefix('-') {
        (true, after_dash.trim_start())
    } else {
        (false, trimmed)
    };

    if let Some((speaker, tail)) = rest.split_once(':') {
        let sp = speaker.trim();
        let sp_clean = sp.trim_start_matches("<i>").trim_end_matches("</i>").trim();
        let looks_like_speaker = !sp_clean.is_empty()
            && sp_clean.len() <= 28
            && sp_clean.chars().all(|c| {
                c.is_ascii_uppercase()
                    || c.is_ascii_digit()
                    || matches!(c, ' ' | '.' | '\'' | '-' | '#')
            })
            && sp_clean.chars().any(|c| c.is_ascii_alphabetic());
        if looks_like_speaker {
            let clean_tail = tail.trim_start();
            if clean_tail.is_empty() {
                return String::new();
            }
            return if has_dash {
                format!("- {clean_tail}")
            } else {
                clean_tail.to_string()
            };
        }
    }

    line.trim().to_string()
}

fn clean_sdh_line(raw: &str) -> Option<String> {
    if raw.contains('♪') || raw.contains('♫') {
        return None;
    }
    let no_brackets = strip_bracket_pairs(raw, '[', ']');
    let no_parens = strip_bracket_pairs(&no_brackets, '(', ')');
    let no_speaker = strip_speaker_prefix(&no_parens);

    // Strip empty formatting tags left behind like `<i></i>` or `<b> </b>`.
    let collapsed = no_speaker
        .replace("<i></i>", "")
        .replace("<i> </i>", "")
        .replace("<b></b>", "")
        .replace("<u></u>", "");
    let trimmed = collapsed.trim();
    if trimmed.is_empty() || trimmed == "-" || trimmed == "<i>" || trimmed == "</i>" {
        None
    } else {
        // Normalize internal multiple spaces.
        let normalized: String = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
        if normalized.is_empty() || normalized == "-" {
            None
        } else {
            Some(normalized)
        }
    }
}

/// Strip SDH / Hearing-Impaired cues (`[music]`, `(SIGHS)`, `♪`, `SPEAKER:` prefixes) from SRT text
/// and renumber surviving cues cleanly.
pub fn strip_sdh_hi_tags(srt: &str) -> String {
    let cues = parse_srt_cues(srt);
    if cues.is_empty() {
        let kept: Vec<String> = srt.lines().filter_map(clean_sdh_line).collect();
        return kept.join("\n");
    }

    let mut cleaned_cues = Vec::with_capacity(cues.len());
    for mut cue in cues {
        let lines: Vec<String> = cue.lines.iter().filter_map(|l| clean_sdh_line(l)).collect();
        if !lines.is_empty() {
            cue.lines = lines;
            cleaned_cues.push(cue);
        }
    }
    format_srt_cues(&cleaned_cues)
}

fn clean_ocr_text_line(line: &str) -> String {
    let mut s = line.to_string();
    // Unambiguous pipe/lowercase-L OCR confusions from DVD/PGS OCR.
    for (bad, good) in [
        ("|t's", "It's"),
        ("|t is", "It is"),
        ("|n ", "In "),
        ("|s ", "Is "),
        ("l'm", "I'm"),
        ("l'll", "I'll"),
        ("l've", "I've"),
        ("l'd", "I'd"),
    ] {
        s = s.replace(bad, good);
    }

    // Token-level unambiguous fixes (standalone `|` -> `I`, `l` before known English auxiliaries).
    let tokens: Vec<&str> = s.split_whitespace().collect();
    let mut fixed_tokens = Vec::with_capacity(tokens.len());
    for (idx, tok) in tokens.iter().enumerate() {
        let next = tokens.get(idx + 1).copied().unwrap_or("");
        let next_lower = next
            .trim_matches(|c: char| !c.is_ascii_alphanumeric() && c != '\'')
            .to_ascii_lowercase();
        let replaced = if *tok == "|"
            || (*tok == "l"
                && matches!(
                    next_lower.as_str(),
                    "am" | "was"
                        | "were"
                        | "have"
                        | "had"
                        | "will"
                        | "would"
                        | "can"
                        | "can't"
                        | "could"
                        | "don't"
                        | "didn't"
                        | "know"
                        | "think"
                        | "want"
                        | "need"
                        | "see"
                        | "guess"
                        | "hope"
                )) {
            "I"
        } else {
            *tok
        };
        fixed_tokens.push(replaced);
    }

    let joined = fixed_tokens.join(" ");
    joined
        .replace(" ,", ",")
        .replace(" .", ".")
        .replace(" ?", "?")
        .replace(" !", "!")
}

/// Clean common DVD/PGS OCR artifacts (`l'm`, `|`, spacing before punctuation) while preserving
/// SRT timing lines and cue indices untouched.
pub fn clean_ocr_errors(content: &str) -> String {
    let normalized = content.replace("\r\n", "\n").replace('\r', "\n");
    let mut out_lines = Vec::new();
    for line in normalized.split('\n') {
        let trimmed = line.trim();
        if trimmed.is_empty()
            || trimmed.bytes().all(|b| b.is_ascii_digit())
            || try_convert_srt_timing_line(trimmed).is_some()
        {
            out_lines.push(line.to_string());
        } else {
            out_lines.push(clean_ocr_text_line(line));
        }
    }
    out_lines.join("\n")
}

/// Lightweight projection of `MediaInfoSummary` for fast DB-only subtitle slot evaluation
/// without deserializing unrelated video/audio track arrays or touching the filesystem.
#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct CachedMediaInfoSubProjection {
    audio_languages: Vec<String>,
    subtitle_tracks: Vec<MediaSubtitleTrack>,
}

/// Parse cached embedded subtitle tracks directly from a JSON array string
/// (for example `json_extract(mediainfo_json, '$.subtitle_tracks')`) without filesystem I/O.
pub fn parse_cached_embedded_tracks_json(raw_tracks_json: Option<&str>) -> Vec<MediaSubtitleTrack> {
    let Some(raw) = raw_tracks_json.map(str::trim).filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    serde_json::from_str::<Vec<MediaSubtitleTrack>>(raw).unwrap_or_default()
}

/// Extract cached embedded subtitle tracks and audio languages from `media_file_details.mediainfo_json`
/// without performing any filesystem `stat()` or container probing.
pub fn parse_cached_mediainfo_tracks(
    raw_mediainfo_json: Option<&str>,
) -> (Vec<MediaSubtitleTrack>, Vec<String>) {
    let Some(raw) = raw_mediainfo_json.map(str::trim).filter(|s| !s.is_empty()) else {
        return (Vec::new(), Vec::new());
    };
    let Ok(proj) = serde_json::from_str::<CachedMediaInfoSubProjection>(raw) else {
        return (Vec::new(), Vec::new());
    };
    (proj.subtitle_tracks, proj.audio_languages)
}

/// Parse cached `languages_json` (array of language strings) without allocating an intermediate `Value`.
pub fn parse_cached_audio_languages_json(raw_langs_json: Option<&str>) -> Vec<String> {
    let Some(raw) = raw_langs_json.map(str::trim).filter(|s| !s.is_empty()) else {
        return Vec::new();
    };
    if let Ok(langs) = serde_json::from_str::<Vec<String>>(raw) {
        return langs;
    }
    serde_json::from_str::<serde_json::Value>(raw)
        .ok()
        .and_then(|v| {
            v.as_array().map(|arr| {
                arr.iter()
                    .filter_map(serde_json::Value::as_str)
                    .map(ToOwned::to_owned)
                    .collect()
            })
        })
        .unwrap_or_default()
}

/// Compute cheap inode/stat fingerprint (`"{dev}:{ino}:{size}:{mtime_unix}"`).
pub fn file_mediainfo_fingerprint(path: &Path) -> Option<String> {
    let meta = std::fs::metadata(path).ok()?;
    let mtime = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| i64::try_from(d.as_secs()).unwrap_or(0))
        .unwrap_or(0);
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        Some(mediainfo_fingerprint(
            meta.dev(),
            meta.ino(),
            meta.len(),
            mtime,
        ))
    }
    #[cfg(not(unix))]
    {
        Some(mediainfo_fingerprint(0, 0, meta.len(), mtime))
    }
}

/// Search can use cached metadata or a bounded container header. Keep a cache
/// miss local to the search, since storing MediaInfo requires byte verification.
#[cfg(feature = "subtitles")]
pub(crate) async fn probe_embedded_tracks_for_search(
    db: &Database,
    media_file_id: &str,
    video_path: &Path,
) -> Result<EmbeddedProbeResult> {
    let missing = || MonarrError::NotFound("media file".into());
    let (file, digest) = db
        .subtitle_search_candidate(media_file_id)
        .await?
        .filter(|(file, _)| file.path == video_path)
        .ok_or_else(missing)?;
    let result = read_embedded_tracks(db, media_file_id, video_path).await?;
    if !result.cache_hit
        && !db
            .subtitle_search_candidate(media_file_id)
            .await?
            .is_some_and(|(current, sha)| {
                crate::subtitle_module::same_scan_target(&file, &current) && sha == digest
            })
    {
        return Err(missing());
    }
    Ok(result)
}

/// Resolve embedded subtitle tracks by consuming `0020` `media_file_details` (`MediaInfoSummary` +
/// `mediainfo_fingerprint`) first, falling back to the pure-Rust MKV/MP4 header probe only on cache
/// miss/staleness and caching the probed summary back into `media_file_details`.
pub async fn probe_embedded_tracks_cached(
    db: &Database,
    media_file_id: &str,
    video_path: &Path,
) -> Result<EmbeddedProbeResult> {
    if db
        .verified_media_file(media_file_id)
        .await?
        .is_none_or(|f| f.path != video_path)
    {
        return Err(MonarrError::NotFound("media file".into()));
    }
    let result = read_embedded_tracks(db, media_file_id, video_path).await?;
    if result.cache_hit {
        return Ok(result);
    }
    let mut summary = MediaInfoSummary {
        probe_source: result.probe_source.clone(),
        subtitle_languages: result
            .tracks
            .iter()
            .filter_map(|t| t.language.clone())
            .collect(),
        subtitle_tracks: result.tracks.clone(),
        ..Default::default()
    };
    if let Some(ext) = video_path.extension().and_then(|e| e.to_str()) {
        summary.container = Some(ext.to_ascii_lowercase());
    }

    let fingerprint = result
        .fingerprint
        .as_deref()
        .ok_or_else(|| MonarrError::NotFound("media file".into()))?;
    db.save_verified_mediainfo(media_file_id, &summary, fingerprint)
        .await?;
    Ok(result)
}

async fn read_embedded_tracks(
    db: &Database,
    media_file_id: &str,
    video_path: &Path,
) -> Result<EmbeddedProbeResult> {
    let (current_fp, cached) = cached_embedded_tracks(db, media_file_id, video_path).await?;
    if let Some(result) = cached {
        return Ok(result);
    }

    let probe_path = video_path.to_path_buf();
    let tracks =
        tokio::task::spawn_blocking(move || probe_container_embedded_subtitles(&probe_path))
            .await
            .map_err(|e| MonarrError::Internal(format!("container probe task failed: {e}")))?;
    Ok(EmbeddedProbeResult {
        audio_languages: Vec::new(),
        audio_verified: false,
        tracks,
        cache_hit: false,
        probe_source: "container_header".to_string(),
        fingerprint: current_fp,
    })
}

/// Passive lookup for an already scoped file. A matching fingerprint can
/// filter a sweep, but cannot authorize probing, writing or enqueueing.
pub(crate) async fn cached_embedded_tracks(
    db: &Database,
    media_file_id: &str,
    video_path: &Path,
) -> Result<(Option<String>, Option<EmbeddedProbeResult>)> {
    let path_buf = video_path.to_path_buf();
    let current_fp = tokio::task::spawn_blocking(move || file_mediainfo_fingerprint(&path_buf))
        .await
        .ok()
        .flatten();

    let mf_id = media_file_id.to_string();
    let cached: Option<(Option<String>, Option<String>)> = db
        .with_conn(move |conn| {
            conn.query_row(
                "SELECT mediainfo_json, mediainfo_fingerprint
                 FROM media_file_details d JOIN media_files f ON f.id=d.media_file_id
                 WHERE d.media_file_id = ?1 AND f.superseded = 0",
                params![mf_id],
                |r| Ok((r.get(0)?, r.get(1)?)),
            )
            .optional()
            .map_err(|e| MonarrError::Database(e.to_string()))
        })
        .await?;

    let probe = cached.and_then(|(raw, fingerprint)| {
        cached_probe(
            raw.as_deref()?,
            fingerprint.as_deref()?,
            current_fp.as_deref()?,
        )
    });
    Ok((current_fp, probe))
}

// FFprobe produces both an aggregate and a row for every stream. A header-only
// cache, an unlabelled stream or conflicting language sets cannot prove absence.
pub(crate) fn unambiguous_audio(summary: &monarr_core::MediaInfoSummary) -> bool {
    use std::collections::HashSet;
    fn language(tag: &str) -> Option<String> {
        let normalized = normalize_lang_code(tag);
        let valid = (2..=3).contains(&normalized.len())
            && normalized.bytes().all(|b| b.is_ascii_alphabetic())
            && !matches!(
                normalized.as_str(),
                "und" | "unk" | "mul" | "mis" | "zxx" | "xx" | "zz"
            );
        valid.then_some(normalized)
    }
    if !matches!(
        summary.probe_source.as_str(),
        "ffprobe" | "native_container"
    ) || summary.audio_tracks.is_empty()
    {
        return false;
    }
    let mut streams = HashSet::new();
    let mut languages = HashSet::new();
    for track in &summary.audio_tracks {
        let Some(lang) = track.language.as_deref().and_then(language) else {
            return false;
        };
        if !streams.insert(track.stream_index) {
            return false;
        }
        languages.insert(lang);
    }
    summary
        .audio_languages
        .iter()
        .map(|tag| language(tag))
        .collect::<Option<HashSet<_>>>()
        .is_some_and(|reported| reported == languages)
}

pub(crate) fn cached_probe(
    raw: &str,
    fingerprint: &str,
    current: &str,
) -> Option<EmbeddedProbeResult> {
    if current != fingerprint {
        return None;
    }
    let summary = serde_json::from_str::<MediaInfoSummary>(raw).ok()?;
    let audio_verified = unambiguous_audio(&summary);
    let audio_languages = if summary.audio_tracks.is_empty() {
        summary.audio_languages
    } else {
        summary
            .audio_tracks
            .into_iter()
            .map(|track| track.language.unwrap_or_else(|| "und".into()))
            .collect()
    };
    Some(EmbeddedProbeResult {
        audio_languages,
        audio_verified,
        tracks: summary.subtitle_tracks,
        cache_hit: true,
        probe_source: if summary.probe_source.is_empty() {
            "mediainfo_cache".to_string()
        } else {
            summary.probe_source
        },
        fingerprint: Some(fingerprint.to_owned()),
    })
}

/// Pure-Rust bounded embedded subtitle probe for MKV (`FlagForced`, `FlagHearingImpaired`, `FlagDefault`, `Name`)
/// and MP4 (fast-start head `moov` OR non-fast-start EOF `moov` via seek).
pub fn probe_container_embedded_subtitles(video_path: &Path) -> Vec<MediaSubtitleTrack> {
    let Ok(mut file) = File::open(video_path) else {
        return Vec::new();
    };
    let mut head = [0u8; 16];
    let Ok(n) = file.read(&mut head) else {
        return Vec::new();
    };
    if n < 12 {
        return Vec::new();
    }

    if head.starts_with(&[0x1A, 0x45, 0xDF, 0xA3]) {
        if file.seek(SeekFrom::Start(0)).is_err() {
            return Vec::new();
        }
        let mut buf = Vec::new();
        let mut limited = file.take(MKV_PROBE_CAP_BYTES as u64);
        if limited.read_to_end(&mut buf).is_err() {
            return Vec::new();
        }
        parse_mkv_subtitles(&buf)
    } else if &head[4..8] == b"ftyp" {
        probe_mp4_moov_seek(&mut file)
    } else {
        Vec::new()
    }
}

fn read_ebml_vint_id(data: &[u8], pos: usize) -> Option<(u32, usize)> {
    let first = *data.get(pos)?;
    if first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    if len > 4 || pos + len > data.len() {
        return None;
    }
    let mut id = 0u32;
    for &b in &data[pos..pos + len] {
        id = (id << 8) | u32::from(b);
    }
    Some((id, len))
}

fn read_ebml_vint_size(data: &[u8], pos: usize) -> Option<(Option<usize>, usize)> {
    let first = *data.get(pos)?;
    if first == 0 {
        return None;
    }
    let len = first.leading_zeros() as usize + 1;
    if len > 8 || pos + len > data.len() {
        return None;
    }
    let mask = if len == 8 { 0 } else { 0xFFu8 >> len };
    let mut val = u64::from(first & mask);
    let mut all_ones = (first & mask) == mask;
    for &b in &data[pos + 1..pos + len] {
        if b != 0xFF {
            all_ones = false;
        }
        val = (val << 8) | u64::from(b);
    }
    if all_ones {
        Some((None, len))
    } else {
        Some((usize::try_from(val).ok(), len))
    }
}

fn read_ebml_uint(payload: &[u8]) -> u64 {
    let mut v = 0u64;
    for &b in payload.iter().take(8) {
        v = (v << 8) | u64::from(b);
    }
    v
}

fn detect_flags_from_track_name(name: &str) -> (bool, bool) {
    let lower = name.to_ascii_lowercase();
    let forced = lower.contains("forced") || lower.contains("signs");
    let hi = lower.contains("sdh")
        || lower.contains("hearing impaired")
        || lower.contains("closed caption")
        || lower
            .split(|c: char| !c.is_ascii_alphanumeric())
            .any(|t| t == "cc" || t == "hi");
    (forced, hi)
}

fn parse_mkv_subtitles(data: &[u8]) -> Vec<MediaSubtitleTrack> {
    let mut tracks = Vec::new();
    let mut i = 0usize;
    let mut track_idx = 0u32;
    while i + 4 < data.len() {
        if data[i] == 0xAE {
            if let Some((Some(sz), sz_len)) = read_ebml_vint_size(data, i + 1) {
                let start = i + 1 + sz_len;
                let end = start.saturating_add(sz).min(data.len());
                if end > start {
                    if let Some(maybe_track) = parse_mkv_track_entry(&data[start..end], track_idx) {
                        if let Some(track) = maybe_track {
                            tracks.push(track);
                        }
                        track_idx = track_idx.saturating_add(1);
                        i = end;
                        continue;
                    }
                }
            }
        }
        i += 1;
    }
    tracks
}

fn parse_mkv_track_entry(entry: &[u8], stream_index: u32) -> Option<Option<MediaSubtitleTrack>> {
    let mut pos = 0usize;
    let mut is_sub = false;
    let mut saw_track_type = false;
    let mut codec = String::from("subrip");
    let mut lang: Option<String> = None;
    let mut bcp47: Option<String> = None;
    let mut title: Option<String> = None;
    let mut flag_default = false;
    let mut flag_forced = false;
    let mut flag_hi = false;

    while pos < entry.len() {
        let (id, id_len) = read_ebml_vint_id(entry, pos)?;
        let (sz_opt, sz_len) = read_ebml_vint_size(entry, pos + id_len)?;
        let sz = sz_opt?;
        let val_start = pos + id_len + sz_len;
        let val_end = val_start.checked_add(sz)?;
        if val_end > entry.len() {
            break;
        }
        let payload = &entry[val_start..val_end];
        match id {
            0xD7 => {
                // TrackNumber is 1-based; stream_index is the 0-based container TrackEntry index.
            }
            0x83 if payload.len() == 1 => {
                saw_track_type = true;
                if payload[0] == 0x11 {
                    is_sub = true;
                }
            }
            0x86 => {
                let raw_codec = String::from_utf8_lossy(payload)
                    .trim_matches('\0')
                    .to_string();
                if !raw_codec.is_empty() {
                    codec = raw_codec;
                }
            }
            0x88 => flag_default = read_ebml_uint(payload) != 0,
            0x55AA => flag_forced = read_ebml_uint(payload) != 0,
            0x55AB => flag_hi = read_ebml_uint(payload) != 0,
            0x536E => {
                let s = String::from_utf8_lossy(payload)
                    .trim_matches('\0')
                    .trim()
                    .to_string();
                if !s.is_empty() {
                    let (name_forced, name_hi) = detect_flags_from_track_name(&s);
                    flag_forced |= name_forced;
                    flag_hi |= name_hi;
                    title = Some(s);
                }
            }
            0x22B59C => {
                let s = String::from_utf8_lossy(payload)
                    .trim_matches('\0')
                    .to_string();
                if !s.is_empty() {
                    lang = Some(normalize_lang_code(&s));
                }
            }
            0x22B59D => {
                let s = String::from_utf8_lossy(payload)
                    .trim_matches('\0')
                    .to_string();
                if !s.is_empty() {
                    bcp47 = Some(normalize_lang_code(&s));
                }
            }
            _ => {}
        }
        pos = val_end;
    }

    if !saw_track_type {
        return None;
    }
    if !is_sub {
        return Some(None);
    }

    Some(Some(MediaSubtitleTrack {
        stream_index,
        codec,
        language: Some(bcp47.or(lang).unwrap_or_else(|| "und".to_string())),
        title,
        default: flag_default,
        forced: flag_forced,
        hearing_impaired: flag_hi,
    }))
}

/// Walk top-level MP4 boxes via `Seek` to locate `moov` whether at head or EOF,
/// then parse subtitle `trak` atoms bounded to `MP4_MOOV_CAP_BYTES`.
fn probe_mp4_moov_seek(file: &mut File) -> Vec<MediaSubtitleTrack> {
    let Ok(file_len) = file.seek(SeekFrom::End(0)) else {
        return Vec::new();
    };
    let mut offset = 0u64;
    let mut hops = 0usize;
    while offset.checked_add(8).is_some_and(|e| e <= file_len) && hops < 128 {
        hops += 1;
        if file.seek(SeekFrom::Start(offset)).is_err() {
            break;
        }
        let mut hdr = [0u8; 16];
        let to_read = usize::try_from((file_len - offset).min(16)).unwrap_or(8);
        if file.read_exact(&mut hdr[..to_read.min(8)]).is_err() {
            break;
        }
        let size32 = u32::from_be_bytes([hdr[0], hdr[1], hdr[2], hdr[3]]);
        let box_type = [hdr[4], hdr[5], hdr[6], hdr[7]];
        let (hdr_len, total_len) = if size32 == 1 {
            if to_read < 16 || file.read_exact(&mut hdr[8..16]).is_err() {
                break;
            }
            let sz64 = u64::from_be_bytes(hdr[8..16].try_into().unwrap_or([0; 8]));
            (16u64, sz64)
        } else if size32 == 0 {
            (8u64, file_len - offset)
        } else {
            (8u64, u64::from(size32))
        };
        let Some(box_end) = offset.checked_add(total_len) else {
            break;
        };
        if total_len < hdr_len || box_end > file_len {
            break;
        }
        if &box_type == b"moov" {
            let payload_len = (total_len - hdr_len).min(MP4_MOOV_CAP_BYTES as u64) as usize;
            let mut moov = vec![0u8; payload_len];
            if file.read_exact(&mut moov).is_ok() {
                let mut tracks = Vec::new();
                collect_mp4_moov_subtitles(&moov, &mut tracks);
                return tracks;
            }
            break;
        }
        offset = box_end;
    }
    Vec::new()
}

fn read_mp4_box(data: &[u8], pos: usize) -> Option<([u8; 4], &[u8], usize)> {
    let end8 = pos.checked_add(8)?;
    if end8 > data.len() {
        return None;
    }
    let size32 = u32::from_be_bytes([data[pos], data[pos + 1], data[pos + 2], data[pos + 3]]);
    let box_type = [data[pos + 4], data[pos + 5], data[pos + 6], data[pos + 7]];
    let (hdr, total) = if size32 == 1 {
        let end16 = pos.checked_add(16)?;
        if end16 > data.len() {
            return None;
        }
        let sz64 = u64::from_be_bytes(data[pos + 8..end16].try_into().ok()?);
        (16usize, usize::try_from(sz64).ok()?)
    } else if size32 == 0 {
        (8usize, data.len() - pos)
    } else {
        (8usize, size32 as usize)
    };
    let end = pos.checked_add(total)?;
    if total < hdr || end > data.len() {
        return None;
    }
    Some((box_type, &data[pos + hdr..end], end))
}

fn collect_mp4_moov_subtitles(moov: &[u8], out: &mut Vec<MediaSubtitleTrack>) {
    let mut pos = 0usize;
    let mut trak_idx = 0u32;
    while pos + 8 <= moov.len() {
        let Some((t, payload, next)) = read_mp4_box(moov, pos) else {
            break;
        };
        if &t == b"trak" {
            collect_mp4_trak_subtitle(payload, trak_idx, out);
            trak_idx = trak_idx.saturating_add(1);
        }
        pos = next;
    }
}

fn collect_mp4_trak_subtitle(trak: &[u8], stream_index: u32, out: &mut Vec<MediaSubtitleTrack>) {
    let mut pos = 0usize;
    let mut is_sub = false;
    let mut lang: Option<String> = None;
    let mut title: Option<String> = None;
    let mut forced = false;
    let mut hi = false;
    let mut codec = String::from("tx3g");

    while pos + 8 <= trak.len() {
        let Some((t, payload, next)) = read_mp4_box(trak, pos) else {
            break;
        };
        if &t == b"mdia" {
            let mut mpos = 0usize;
            while mpos + 8 <= payload.len() {
                let Some((mt, mp, mnext)) = read_mp4_box(payload, mpos) else {
                    break;
                };
                if &mt == b"hdlr" && mp.len() >= 12 {
                    let subtype = &mp[8..12];
                    if matches!(subtype, b"sbtl" | b"text" | b"tx3g") {
                        is_sub = true;
                        if mp.len() > 24 {
                            let name_raw = String::from_utf8_lossy(&mp[24..])
                                .trim_matches('\0')
                                .trim()
                                .to_string();
                            if !name_raw.is_empty() {
                                let (nf, nhi) = detect_flags_from_track_name(&name_raw);
                                forced |= nf;
                                hi |= nhi;
                                title = Some(name_raw);
                            }
                        }
                    }
                } else if &mt == b"mdhd" && !mp.is_empty() {
                    let lang_off = if mp[0] == 1 { 32 } else { 20 };
                    if mp.len() >= lang_off + 2 {
                        let code = u16::from_be_bytes([mp[lang_off], mp[lang_off + 1]]);
                        let c1 = (((code >> 10) & 0x1F) as u8).saturating_add(0x60);
                        let c2 = (((code >> 5) & 0x1F) as u8).saturating_add(0x60);
                        let c3 = ((code & 0x1F) as u8).saturating_add(0x60);
                        if c1.is_ascii_lowercase()
                            && c2.is_ascii_lowercase()
                            && c3.is_ascii_lowercase()
                        {
                            let s = String::from_utf8_lossy(&[c1, c2, c3]).to_string();
                            lang = Some(normalize_lang_code(&s));
                        }
                    }
                } else if &mt == b"minf" {
                    if let Some(stsd_codec) = find_mp4_stsd_codec(mp) {
                        codec = stsd_codec;
                    }
                }
                mpos = mnext;
            }
        } else if &t == b"udta" {
            let mut upos = 0usize;
            while upos + 8 <= payload.len() {
                let Some((ut, up, unext)) = read_mp4_box(payload, upos) else {
                    break;
                };
                if &ut == b"name" {
                    let s = String::from_utf8_lossy(up)
                        .trim_matches('\0')
                        .trim()
                        .to_string();
                    if !s.is_empty() {
                        let (nf, nhi) = detect_flags_from_track_name(&s);
                        forced |= nf;
                        hi |= nhi;
                        title = Some(s);
                    }
                }
                upos = unext;
            }
        }
        pos = next;
    }

    if is_sub {
        out.push(MediaSubtitleTrack {
            stream_index,
            codec,
            language: Some(lang.unwrap_or_else(|| "und".to_string())),
            title,
            default: false,
            forced,
            hearing_impaired: hi,
        });
    }
}

fn find_mp4_stsd_codec(minf: &[u8]) -> Option<String> {
    let mut pos = 0usize;
    while pos + 8 <= minf.len() {
        let (t, payload, next) = read_mp4_box(minf, pos)?;
        if &t == b"stbl" {
            let mut spos = 0usize;
            while spos + 8 <= payload.len() {
                let (st, sp, snext) = read_mp4_box(payload, spos)?;
                if &st == b"stsd" && sp.len() >= 16 {
                    let fourcc = String::from_utf8_lossy(&sp[12..16]).to_string();
                    return Some(fourcc);
                }
                spos = snext;
            }
        }
        pos = next;
    }
    None
}

/// Strictly validate that `sidecar_path` is a safe, non-escaping direct child of `video_path.parent()`
/// matching `{video_stem}.*.{allowlisted_ext}` and never aliasing the video file itself.
pub fn validate_sidecar_target_path(video_path: &Path, sidecar_path: &Path) -> Result<PathBuf> {
    if sidecar_path
        .components()
        .any(|c| matches!(c, Component::ParentDir))
    {
        return Err(MonarrError::Policy(
            "sidecar path must not contain '..' traversal components".into(),
        ));
    }
    let video_parent = video_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| MonarrError::Parse("video path has no parent directory".into()))?;
    let sidecar_parent = sidecar_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| MonarrError::Parse("sidecar path has no parent directory".into()))?;

    let canon_video_parent = std::fs::canonicalize(video_parent)?;
    let canon_sidecar_parent = std::fs::canonicalize(sidecar_parent)?;
    if canon_video_parent != canon_sidecar_parent {
        return Err(MonarrError::Policy(
            "sidecar path escapes parent directory of tracked video file".into(),
        ));
    }

    let video_name = video_path
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    let sidecar_name = sidecar_path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| MonarrError::Parse("invalid UTF-8 sidecar filename".into()))?;
    if sidecar_name == video_name {
        return Err(MonarrError::Policy(
            "sidecar path cannot match tracked video filename".into(),
        ));
    }

    let video_stem = video_path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| MonarrError::Parse("video path missing file stem".into()))?;
    let ext = sidecar_path
        .extension()
        .and_then(|e| e.to_str())
        .ok_or_else(|| MonarrError::Policy("sidecar path missing extension".into()))?;
    if SidecarSubtitleFormat::parse_extension(ext).is_none() {
        return Err(MonarrError::Policy(format!(
            "unsupported sidecar subtitle extension '.{ext}'"
        )));
    }
    let sidecar_stem = sidecar_path
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| MonarrError::Parse("sidecar path missing stem".into()))?;
    let prefix = format!("{video_stem}.");
    if sidecar_stem != video_stem && !sidecar_stem.starts_with(&prefix) {
        return Err(MonarrError::Policy(format!(
            "sidecar '{sidecar_name}' does not match video stem '{video_stem}'"
        )));
    }

    Ok(canon_sidecar_parent.join(sidecar_name))
}

/// Atomically write normalized UTF-8 subtitle content to `sidecar_path` via temp file + `sync_all()` + `rename()`.
pub fn write_sidecar_atomic(
    video_path: &Path,
    sidecar_path: &Path,
    utf8_content: &str,
) -> Result<PathBuf> {
    write_sidecar_checked(video_path, sidecar_path, utf8_content.as_bytes(), None)
}

fn sidecar_write_target(video_path: &Path, sidecar_path: &Path, size: usize) -> Result<PathBuf> {
    if size > MAX_SUBTITLE_BYTES {
        return Err(MonarrError::Policy(format!(
            "subtitle content exceeds {MAX_SUBTITLE_BYTES} byte limit"
        )));
    }
    validate_sidecar_target_path(video_path, sidecar_path)
}

/// Publish a manual upload only if the destination is still free at commit time.
#[cfg(feature = "subtitles")]
pub fn create_sidecar_atomic(
    video_path: &Path,
    sidecar_path: &Path,
    utf8_content: &str,
) -> Result<PathBuf> {
    let target = sidecar_write_target(video_path, sidecar_path, utf8_content.len())?;
    let parent = target
        .parent()
        .ok_or_else(|| MonarrError::Internal("validated sidecar missing parent".into()))?;
    let mut builder = tempfile::Builder::new();
    builder.prefix(".monarr-subtitle-").suffix(".tmp");
    #[cfg(unix)]
    {
        // Match OpenOptions for ordinary sidecars, including the server's umask.
        use std::os::unix::fs::PermissionsExt;
        builder.permissions(std::fs::Permissions::from_mode(0o666));
    }
    let mut staged = builder.tempfile_in(parent)?;
    staged.write_all(utf8_content.as_bytes())?;
    staged.flush()?;
    staged.as_file().sync_all()?;

    // Let the filesystem arbitrate writers outside our process too.
    let _guard = sidecar_commit_lock();
    staged.persist_noclobber(&target).map_err(|err| {
        if err.error.kind() == std::io::ErrorKind::AlreadyExists {
            MonarrError::Policy(
                "conflict: This subtitle file already exists. The existing file was kept. Refresh the subtitle list to review it.".into(),
            )
        } else {
            MonarrError::Io(err.error)
        }
    })?;
    sync_sidecar_parent_dir(parent)?;
    Ok(target)
}

pub(crate) fn check_sidecar_snapshot(path: &Path, original: &[u8]) -> Result<()> {
    if !path.symlink_metadata()?.is_file() || read_subtitle_bytes_bounded(path)? != original {
        return Err(MonarrError::Policy("subtitle changed during sync".into()));
    }
    Ok(())
}

pub(crate) fn sidecar_commit_lock() -> std::sync::MutexGuard<'static, ()> {
    static COMMIT: std::sync::Mutex<()> = std::sync::Mutex::new(());
    COMMIT.lock().unwrap_or_else(|e| e.into_inner())
}

/// Check a sync input snapshot immediately before replacing it, after staging
/// and fsync. Compare raw bytes so even encoding-only edits are respected.
pub(crate) fn write_sidecar_checked(
    video_path: &Path,
    sidecar_path: &Path,
    content: &[u8],
    expected: Option<&[u8]>,
) -> Result<PathBuf> {
    let safe_target = sidecar_write_target(video_path, sidecar_path, content.len())?;
    let parent = safe_target
        .parent()
        .ok_or_else(|| MonarrError::Internal("validated sidecar missing parent".into()))?;
    let video_stem = video_path
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("sub");
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{video_stem}.{}.{seq}.tmp", std::process::id()));

    if let Some(original) = expected.filter(|&bytes| bytes == content) {
        check_sidecar_snapshot(&safe_target, original)?;
        return Ok(safe_target);
    }
    let mut f = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&tmp_path)?;
    let staged = (|| -> Result<()> {
        f.write_all(content)?;
        f.flush()?;
        f.sync_all()?;
        drop(f);
        // Serialize the final check and rename across in-process writers.
        let _guard = sidecar_commit_lock();
        if let Some(original) = expected {
            check_sidecar_snapshot(&safe_target, original)?;
        }
        std::fs::rename(&tmp_path, &safe_target)?;
        sync_sidecar_parent_dir(parent)?;
        Ok(())
    })();
    if let Err(e) = staged {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    Ok(safe_target)
}

pub(crate) fn sync_sidecar_parent_dir(parent: &Path) -> Result<()> {
    #[cfg(unix)]
    {
        let dir = if parent.as_os_str().is_empty() {
            Path::new(".")
        } else {
            parent
        };
        if let Ok(fd) = std::fs::File::open(dir) {
            if let Err(err) = fd.sync_all() {
                if !matches!(
                    err.kind(),
                    std::io::ErrorKind::InvalidInput | std::io::ErrorKind::PermissionDenied
                ) {
                    return Err(MonarrError::Io(err));
                }
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = parent;
    }
    Ok(())
}

fn ensure_sidecar_dest_not_symlink(dest: &Path) -> Result<()> {
    match std::fs::symlink_metadata(dest) {
        Ok(meta) if meta.file_type().is_symlink() => Err(MonarrError::Policy(format!(
            "sidecar destination '{}' must not be a symlink",
            dest.display()
        ))),
        Ok(meta) if !meta.file_type().is_file() => Err(MonarrError::Policy(format!(
            "sidecar destination '{}' must be a regular file",
            dest.display()
        ))),
        Ok(_) => Ok(()),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(MonarrError::Io(e)),
    }
}

fn copy_sidecar_atomic_exdev(src: &Path, safe_dest: &Path, video_stem: &str) -> Result<()> {
    let lmeta = std::fs::symlink_metadata(src)?;
    if !lmeta.file_type().is_file() {
        return Err(MonarrError::Policy(format!(
            "sidecar source '{}' must be a regular file",
            src.display()
        )));
    }
    let mut src_file = File::open(src)?;
    let meta = src_file.metadata()?;
    if !meta.is_file() {
        return Err(MonarrError::Policy(format!(
            "sidecar source '{}' must be a regular file",
            src.display()
        )));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt;
        if lmeta.dev() != meta.dev() || lmeta.ino() != meta.ino() {
            return Err(MonarrError::Policy(format!(
                "sidecar source '{}' changed during open",
                src.display()
            )));
        }
    }

    let parent = safe_dest
        .parent()
        .ok_or_else(|| MonarrError::Internal("validated sidecar missing parent".into()))?;
    let seq = TMP_COUNTER.fetch_add(1, Ordering::Relaxed);
    let tmp_path = parent.join(format!(".{video_stem}.{}.{seq}.tmp", std::process::id()));
    let mut tmp_file = OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(&tmp_path)?;
    let staged = (|| -> Result<()> {
        std::io::copy(&mut src_file, &mut tmp_file)?;
        tmp_file.flush()?;
        tmp_file.sync_all()?;
        drop(tmp_file);
        let _guard = sidecar_commit_lock();
        ensure_sidecar_dest_not_symlink(safe_dest)?;
        std::fs::rename(&tmp_path, safe_dest)?;
        sync_sidecar_parent_dir(parent)?;
        Ok(())
    })();
    if let Err(e) = staged {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(e);
    }
    std::fs::remove_file(src)?;
    Ok(())
}

fn move_sidecar_file(
    src: &Path,
    dest: &Path,
    new_video: &Path,
    force_exdev: bool,
) -> Result<PathBuf> {
    let safe_dest = validate_sidecar_target_path(new_video, dest)?;
    ensure_sidecar_dest_not_symlink(&safe_dest)?;
    let new_stem = new_video
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or("sub");
    if force_exdev {
        copy_sidecar_atomic_exdev(src, &safe_dest, new_stem)?;
        return Ok(safe_dest);
    }
    match std::fs::rename(src, &safe_dest) {
        Ok(()) => Ok(safe_dest),
        Err(e) if e.kind() == std::io::ErrorKind::CrossesDevices => {
            copy_sidecar_atomic_exdev(src, &safe_dest, new_stem)?;
            Ok(safe_dest)
        }
        Err(e) => Err(MonarrError::Io(e)),
    }
}

/// Synchronously co-rename all stem-matching sidecars when Organizer renames a video file.
pub fn rename_sidecars_for_media_file(
    old_video: &Path,
    new_video: &Path,
) -> Result<Vec<(PathBuf, PathBuf)>> {
    let old_stem = old_video
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| MonarrError::Parse("old video missing file stem".into()))?;
    let new_stem = new_video
        .file_stem()
        .and_then(|s| s.to_str())
        .ok_or_else(|| MonarrError::Parse("new video missing file stem".into()))?;
    let new_parent = new_video
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| MonarrError::Parse("new video missing parent".into()))?;

    let sidecars = discover_all_sidecars(old_video);
    let mut moved = Vec::new();
    for sc in sidecars {
        let Some(fname) = sc.path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let Some(suffix_with_ext) = fname.strip_prefix(old_stem) else {
            continue;
        };
        let dest = new_parent.join(format!("{new_stem}{suffix_with_ext}"));
        if dest == new_video || sc.path == old_video {
            continue;
        }
        let safe_dest = move_sidecar_file(&sc.path, &dest, new_video, false)?;
        moved.push((sc.path, safe_dest));
    }
    Ok(moved)
}

/// Path-confined cleanup of sidecar subtitles for a deleted video file (never touches video inodes).
pub fn cleanup_sidecars_for_media_file(video_path: &Path) -> Result<Vec<PathBuf>> {
    let sidecars = discover_all_sidecars(video_path);
    let mut removed = Vec::new();
    for sc in sidecars {
        let validated = validate_sidecar_target_path(video_path, &sc.path)?;
        std::fs::remove_file(&validated)?;
        removed.push(validated);
    }
    Ok(removed)
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn converts_srt_to_webvtt_preserving_commas_in_cue_text() {
        let srt = "\u{feff}1\r\n00:00:01,000 --> 00:00:04,500\r\nHello, world!\r\nSecond line, still comma.\r\n\r\n2\r\n0:00:05,250 --> 00:00:08,5\r\n42\r\n";
        let vtt = srt_to_webvtt(srt);
        assert!(vtt.starts_with("WEBVTT\n\n"));
        assert!(vtt
            .contains("00:00:01.000 --> 00:00:04.500\nHello, world!\nSecond line, still comma.\n"));
        assert!(vtt.contains("00:00:05.250 --> 00:00:08.500\n42\n"));
        assert!(!vtt.contains("\r"));
    }

    #[test]
    fn discovers_sidecars_and_enforces_4mib_cap() {
        let dir = tempdir().unwrap();
        let movie = dir.path().join("Movie.2025.mkv");
        std::fs::write(&movie, b"video").unwrap();
        std::fs::write(
            dir.path().join("Movie.2025.en.srt"),
            b"1\n00:00:00,000 --> 00:00:01,000\nhi\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("Movie.2025.es.forced.vtt"), b"WEBVTT\n\n").unwrap();
        std::fs::write(
            dir.path().join("Movie.2025.srt"),
            b"1\n00:00:00,000 --> 00:00:01,000\nbase\n",
        )
        .unwrap();
        std::fs::write(dir.path().join("Other.en.srt"), b"unrelated").unwrap();

        let tracks = discover_subtitles(&movie);
        assert_eq!(tracks.len(), 3);
        assert_eq!(tracks[0].language, None);
        assert_eq!(tracks[0].format, SubtitleFormat::Srt);
        assert_eq!(tracks[1].language.as_deref(), Some("en"));
        assert_eq!(tracks[1].format, SubtitleFormat::Srt);
        assert_eq!(tracks[2].language.as_deref(), Some("es"));
        assert_eq!(tracks[2].format, SubtitleFormat::Vtt);

        let oversized = dir.path().join("Movie.2025.fr.srt");
        let big = vec![b'a'; MAX_SUBTITLE_BYTES + 1];
        std::fs::write(&oversized, &big).unwrap();
        let err = read_subtitle_bounded(&oversized).unwrap_err();
        assert!(err.to_string().contains("exceeds"));
    }

    #[test]
    fn canonical_sidecar_naming_and_full_discovery() {
        assert_eq!(
            canonical_sidecar_filename("Show.S01E01", "eng", false, false, "srt"),
            "Show.S01E01.en.srt"
        );
        assert_eq!(
            canonical_sidecar_filename("Show.S01E01", "en", true, false, "srt"),
            "Show.S01E01.en.forced.srt"
        );
        assert_eq!(
            canonical_sidecar_filename("Show.S01E01", "en", false, true, "srt"),
            "Show.S01E01.en.sdh.srt"
        );
        assert_eq!(
            canonical_sidecar_filename("Show.S01E01", "ja", false, false, "ass"),
            "Show.S01E01.ja.ass"
        );

        let parsed = parse_sidecar_filename("Movie", "Movie.en.sdh.forced.ass").unwrap();
        assert_eq!(parsed.language.as_deref(), Some("en"));
        assert_eq!(parsed.format, SidecarSubtitleFormat::Ass);
        assert!(parsed.hearing_impaired);
        assert!(parsed.forced);
    }

    #[test]
    fn encoding_rs_transcodes_windows1252_shiftjis_and_utf16_to_utf8() {
        // Windows-1252 café résumé (0xE9 = é)
        let win1252 = b"1\r\n00:00:01,000 --> 00:00:02,000\r\nCaf\xe9 r\xe9sum\xe9\r\n";
        let dec = decode_subtitle_bytes_to_utf8(win1252, Some("fr")).unwrap();
        assert!(dec.content.contains("Café résumé"));
        assert!(!dec.content.contains('\r'));

        // Shift-JIS ("日本語")
        let (sjis_bytes, _, _) = SHIFT_JIS.encode("1\n00:00:01,000 --> 00:00:02,000\n日本語\n");
        let dec_ja = decode_subtitle_bytes_to_utf8(&sjis_bytes, Some("ja")).unwrap();
        assert!(dec_ja.content.contains("日本語"));

        // UTF-16LE with BOM
        let mut utf16 = vec![0xFFu8, 0xFE];
        for cu in "1\n00:00:01,000 --> 00:00:02,000\nHéllo\n".encode_utf16() {
            utf16.extend_from_slice(&cu.to_le_bytes());
        }
        let dec_u16 = decode_subtitle_bytes_to_utf8(&utf16, None).unwrap();
        assert!(dec_u16.content.contains("Héllo"));
        assert_eq!(dec_u16.detected_encoding, "utf-16le");

        // HTML error pages rejected
        assert!(validate_subtitle_content(
            "<!DOCTYPE html><html><body>403</body></html>",
            SidecarSubtitleFormat::Srt
        )
        .is_err());
    }

    #[test]
    fn strips_sdh_hi_tags_cleans_ocr_and_retimes_fps_and_offset() {
        let raw = "\
1
00:00:01,000 --> 00:00:03,000
[DRAMATIC MUSIC PLAYING]

2
00:00:04,000 --> 00:00:06,000
JOHN: (SIGHS) l'm here , l think | know .
♪ La la la ♪
";
        let no_sdh = strip_sdh_hi_tags(raw);
        assert!(!no_sdh.contains("DRAMATIC MUSIC"));
        assert!(!no_sdh.contains("SIGHS"));
        assert!(!no_sdh.contains("JOHN:"));
        assert!(!no_sdh.contains("La la la"));
        assert!(no_sdh.starts_with("1\n00:00:04,000 --> 00:00:06,000\n"));

        let cleaned = clean_ocr_errors(&no_sdh);
        assert!(cleaned.contains("I'm here, I think I know."));

        let shifted = shift_srt_timestamps(&cleaned, 2500);
        assert!(shifted.contains("00:00:06,500 --> 00:00:08,500"));

        let retimed = retime_srt_fps(&cleaned, 25.0, 24.0).unwrap();
        // 4000 * (25/24) = 4167 ms
        assert!(retimed.contains("00:00:04,167"));
    }

    #[test]
    fn probes_mkv_forced_hi_flags_and_eof_moov_mp4() {
        let dir = tempdir().unwrap();

        // MKV with FlagForced=1, FlagHearingImpaired=1, LanguageBCP47="en-US", Name="English SDH"
        let mut entry = Vec::new();
        entry.extend_from_slice(&[0x83, 0x81, 0x11]); // TrackType = subtitle
        entry.extend_from_slice(&[0x88, 0x81, 0x01]); // FlagDefault = 1
        entry.extend_from_slice(&[0x55, 0xAA, 0x81, 0x01]); // FlagForced = 1
        entry.extend_from_slice(&[0x55, 0xAB, 0x81, 0x01]); // FlagHearingImpaired = 1
        entry.extend_from_slice(&[0x22, 0xB5, 0x9D, 0x85]); // LanguageBCP47 len 5
        entry.extend_from_slice(b"en-US");
        entry.extend_from_slice(&[0x53, 0x6E, 0x8B]); // Name len 11
        entry.extend_from_slice(b"English SDH");
        let mut mkv = vec![
            0x1A,
            0x45,
            0xDF,
            0xA3,
            0x80,
            0xAE,
            0x80 | (entry.len() as u8),
        ];
        mkv.extend_from_slice(&entry);
        let mkv_path = dir.path().join("flags.mkv");
        std::fs::write(&mkv_path, &mkv).unwrap();

        let mkv_tracks = probe_container_embedded_subtitles(&mkv_path);
        assert_eq!(mkv_tracks.len(), 1);
        assert_eq!(mkv_tracks[0].language.as_deref(), Some("en"));
        assert!(mkv_tracks[0].default);
        assert!(mkv_tracks[0].forced);
        assert!(mkv_tracks[0].hearing_impaired);

        // Non-fast-start MP4 with huge mdat before moov (> 2 MiB offset, skipped via seek)
        fn mp4_box(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let len = (8 + payload.len()) as u32;
            let mut out = Vec::with_capacity(len as usize);
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(tag);
            out.extend_from_slice(payload);
            out
        }
        let mut mdhd_payload = vec![0u8; 24];
        let packed: u16 = (19 << 10) | (16 << 5) | 1; // spa
        mdhd_payload[20..22].copy_from_slice(&packed.to_be_bytes());
        let mut hdlr_payload = vec![0u8; 16];
        hdlr_payload[8..12].copy_from_slice(b"sbtl");
        let mut mdia_payload = mp4_box(b"mdhd", &mdhd_payload);
        mdia_payload.extend_from_slice(&mp4_box(b"hdlr", &hdlr_payload));
        let mut trak_payload = mp4_box(b"mdia", &mdia_payload);
        trak_payload.extend_from_slice(&mp4_box(b"udta", &mp4_box(b"name", b"Spanish Forced")));
        let moov = mp4_box(b"moov", &mp4_box(b"trak", &trak_payload));

        let mp4_path = dir.path().join("eof_moov.mp4");
        let mut f = File::create(&mp4_path).unwrap();
        f.write_all(&mp4_box(b"ftyp", b"isom\0\0\0\0")).unwrap();
        let mdat_size = 5 * 1024 * 1024u32; // 5 MiB mdat (beyond 4 MiB head reads)
        f.write_all(&(mdat_size + 8).to_be_bytes()).unwrap();
        f.write_all(b"mdat").unwrap();
        f.seek(SeekFrom::Current(i64::from(mdat_size) - 1)).unwrap();
        f.write_all(&[0u8]).unwrap();
        f.write_all(&moov).unwrap();
        drop(f);

        let mp4_tracks = probe_container_embedded_subtitles(&mp4_path);
        assert_eq!(mp4_tracks.len(), 1);
        assert_eq!(mp4_tracks[0].language.as_deref(), Some("es"));
        assert!(mp4_tracks[0].forced);
    }

    #[cfg(feature = "subtitles")]
    #[test]
    fn manual_upload_preserves_existing_and_concurrent_same_language_subtitles() {
        let dir = tempdir().unwrap();
        let video = dir.path().join("Film.mkv");
        std::fs::write(&video, b"video").unwrap();
        let dest = dir.path().join("Film.en.srt");
        let upload = dir.path().join(canonical_sidecar_filename(
            "Film", "eng", false, false, "srt",
        ));
        std::fs::write(&dest, b"Original").unwrap();
        let conflict = create_sidecar_atomic(&video, &upload, "Incoming").unwrap_err();
        assert!(matches!(conflict, MonarrError::Policy(msg) if msg.contains("already exists")));
        assert_eq!(std::fs::read(&dest).unwrap(), b"Original");

        std::fs::remove_file(&dest).unwrap();
        let start = std::sync::Barrier::new(2);
        let write = |content| {
            start.wait();
            create_sidecar_atomic(&video, &upload, content)
        };
        let (first, second) = std::thread::scope(|scope| {
            let first = scope.spawn(|| write("First"));
            let second = write("Second");
            (first.join().unwrap(), second)
        });
        let winner = match (first, second) {
            (Ok(_), Err(MonarrError::Policy(_))) => "First",
            (Err(MonarrError::Policy(_)), Ok(_)) => "Second",
            results => panic!("exactly one upload should succeed: {results:?}"),
        };
        assert_eq!(std::fs::read_to_string(&dest).unwrap(), winner);
        assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 2);
    }

    #[test]
    fn atomic_sidecar_write_path_confinement_and_rename_cleanup() {
        let dir = tempdir().unwrap();
        let video = dir.path().join("Film.mkv");
        std::fs::write(&video, b"video").unwrap();

        // Reject traversal, video overwrite, and unrelated prefix.
        assert!(
            validate_sidecar_target_path(&video, &dir.path().join("../escape.en.srt")).is_err()
        );
        assert!(validate_sidecar_target_path(&video, &video).is_err());
        assert!(validate_sidecar_target_path(&video, &dir.path().join("Other.en.srt")).is_err());
        assert!(validate_sidecar_target_path(&video, &dir.path().join("Film.en.exe")).is_err());

        let sc = dir.path().join("Film.en.srt");
        write_sidecar_atomic(&video, &sc, "1\n00:00:01,000 --> 00:00:02,000\nHi\n").unwrap();
        assert!(sc.exists());

        let renamed_video = dir.path().join("Film (2025).mkv");
        std::fs::rename(&video, &renamed_video).unwrap();
        let moved = rename_sidecars_for_media_file(&video, &renamed_video).unwrap();
        assert_eq!(moved.len(), 1);
        assert!(!sc.exists());
        let new_sc = dir.path().join("Film (2025).en.srt");
        assert!(new_sc.exists());

        let removed = cleanup_sidecars_for_media_file(&renamed_video).unwrap();
        assert_eq!(removed.len(), 1);
        assert!(!new_sc.exists());
        assert!(renamed_video.exists());
    }

    #[test]
    fn parses_db_cached_mediainfo_subtitles_and_audio_without_disk_io() {
        assert!(parse_cached_embedded_tracks_json(None).is_empty());
        assert!(parse_cached_embedded_tracks_json(Some("")).is_empty());
        assert!(parse_cached_embedded_tracks_json(Some("not-json")).is_empty());

        let tracks = parse_cached_embedded_tracks_json(Some(
            r#"[{"stream_index":2,"codec":"subrip","language":"eng","forced":false,"hearing_impaired":true}]"#,
        ));
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].language.as_deref(), Some("eng"));
        assert!(tracks[0].hearing_impaired);

        let (sub_tracks, audio_langs) = parse_cached_mediainfo_tracks(Some(
            r#"{"video_codec":"hevc","audio_languages":["eng","jpn"],"subtitle_tracks":[{"stream_index":3,"codec":"ass","language":"spa","forced":true,"hearing_impaired":false}]}"#,
        ));
        assert_eq!(audio_langs, vec!["eng", "jpn"]);
        assert_eq!(sub_tracks.len(), 1);
        assert_eq!(sub_tracks[0].language.as_deref(), Some("spa"));
        assert!(sub_tracks[0].forced);

        assert_eq!(
            parse_cached_audio_languages_json(Some(r#"["English","French"]"#)),
            vec!["English", "French"]
        );
        assert!(parse_cached_audio_languages_json(Some("[]")).is_empty());
    }

    #[test]
    fn discover_excludes_longer_prefix_variant_video_companions() {
        let dir = tempdir().unwrap();
        let base_video = dir.path().join("A.mkv");
        let ext_video = dir.path().join("A.Extended.mkv");
        let cut_video = dir.path().join("A.Cut.mkv");
        std::fs::write(&base_video, b"base").unwrap();
        std::fs::write(&ext_video, b"ext").unwrap();
        std::fs::write(&cut_video, b"cut").unwrap();

        let base_sub = dir.path().join("A.en.srt");
        let ext_sub = dir.path().join("A.Extended.en.srt");
        let ext_bare = dir.path().join("A.Extended.srt");
        let cut_sub = dir.path().join("A.Cut.en.srt");
        let cut_bare = dir.path().join("A.Cut.srt");
        for p in [&base_sub, &ext_sub, &ext_bare, &cut_sub, &cut_bare] {
            std::fs::write(p, b"1\n00:00:00,000 --> 00:00:01,000\nhi\n").unwrap();
        }

        let base_tracks = discover_subtitles(&base_video);
        assert_eq!(base_tracks.len(), 1);
        assert_eq!(base_tracks[0].path, base_sub);
        assert_eq!(discover_all_sidecars(&base_video).len(), 1);

        let ext_tracks = discover_subtitles(&ext_video);
        assert_eq!(ext_tracks.len(), 2);
        assert!(ext_tracks.iter().any(|t| t.path == ext_sub));
        assert!(ext_tracks.iter().any(|t| t.path == ext_bare));

        let cut_tracks = discover_subtitles(&cut_video);
        assert_eq!(cut_tracks.len(), 2);
        assert!(cut_tracks.iter().any(|t| t.path == cut_sub));
        assert!(cut_tracks.iter().any(|t| t.path == cut_bare));
    }

    #[test]
    fn discover_fails_closed_on_tied_same_stem_videos() {
        let dir = tempdir().unwrap();
        let mkv = dir.path().join("Movie.mkv");
        let mp4 = dir.path().join("Movie.mp4");
        let sub = dir.path().join("Movie.en.srt");
        std::fs::write(&mkv, b"mkv").unwrap();
        std::fs::write(&mp4, b"mp4").unwrap();
        std::fs::write(&sub, b"1\n00:00:00,000 --> 00:00:01,000\nhi\n").unwrap();

        assert!(discover_all_sidecars(&mkv).is_empty());
        assert!(discover_subtitles(&mkv).is_empty());
        assert!(cleanup_sidecars_for_media_file(&mkv).unwrap().is_empty());
        assert!(sub.exists());
    }

    #[cfg(unix)]
    #[test]
    fn discover_and_read_reject_symlinks_and_nonregular_files() {
        let dir = tempdir().unwrap();
        let film = dir.path().join("Film.mkv");
        let regular_sub = dir.path().join("Film.en.srt");
        let target_sub = dir.path().join("Target.srt");
        let symlink_sub = dir.path().join("Film.fr.srt");
        let dir_sub = dir.path().join("Film.de.srt");
        std::fs::write(&film, b"video").unwrap();
        std::fs::write(&regular_sub, b"1\n00:00:00,000 --> 00:00:01,000\nhi\n").unwrap();
        std::fs::write(&target_sub, b"1\n00:00:00,000 --> 00:00:01,000\nsecret\n").unwrap();
        std::os::unix::fs::symlink(&target_sub, &symlink_sub).unwrap();
        std::fs::create_dir(&dir_sub).unwrap();

        let tracks = discover_subtitles(&film);
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].path, regular_sub);
        assert!(read_subtitle_bounded(&symlink_sub).is_err());

        let symlink_video = dir.path().join("SymlinkVideo.mkv");
        let symlink_video_sub = dir.path().join("SymlinkVideo.en.srt");
        std::os::unix::fs::symlink(&film, &symlink_video).unwrap();
        std::fs::write(
            &symlink_video_sub,
            b"1\n00:00:00,000 --> 00:00:01,000\nhi\n",
        )
        .unwrap();
        assert!(discover_all_sidecars(&symlink_video).is_empty());
        assert!(discover_subtitles(&symlink_video).is_empty());
    }

    #[test]
    fn discover_ignores_non_media_and_preserves_modifier_stem_ownership() {
        let dir = tempdir().unwrap();
        let base_video = dir.path().join("Movie.mkv");
        let forced_video = dir.path().join("Movie.forced.mkv");
        let base_sub = dir.path().join("Movie.en.srt");
        let forced_sub = dir.path().join("Movie.forced.en.srt");
        let unrelated_sub = dir.path().join("Other.en.srt");
        let nfo = dir.path().join("Movie.nfo");
        let nested_dir = dir.path().join("Movie.en.srt.dir");
        std::fs::write(&base_video, b"base").unwrap();
        std::fs::write(&forced_video, b"forced").unwrap();
        std::fs::write(&base_sub, b"1\n00:00:00,000 --> 00:00:01,000\nbase\n").unwrap();
        std::fs::write(&forced_sub, b"1\n00:00:00,000 --> 00:00:01,000\nforced\n").unwrap();
        std::fs::write(&unrelated_sub, b"unrelated").unwrap();
        std::fs::write(&nfo, b"<movie/>").unwrap();
        std::fs::create_dir(&nested_dir).unwrap();

        let base_tracks = discover_subtitles(&base_video);
        assert_eq!(base_tracks.len(), 1);
        assert_eq!(base_tracks[0].path, base_sub);

        let forced_tracks = discover_subtitles(&forced_video);
        assert_eq!(forced_tracks.len(), 1);
        assert_eq!(forced_tracks[0].path, forced_sub);
    }

    #[cfg(unix)]
    #[test]
    fn discover_fails_closed_on_tied_same_stem_symlink_video() {
        let dir = tempdir().unwrap();
        let mkv = dir.path().join("Movie.mkv");
        let target = dir.path().join("Target.mp4");
        let symlink_mp4 = dir.path().join("Movie.mp4");
        let sub = dir.path().join("Movie.en.srt");
        std::fs::write(&mkv, b"mkv").unwrap();
        std::fs::write(&target, b"mp4").unwrap();
        std::os::unix::fs::symlink(&target, &symlink_mp4).unwrap();
        std::fs::write(&sub, b"1\n00:00:00,000 --> 00:00:01,000\nhi\n").unwrap();

        assert!(discover_all_sidecars(&mkv).is_empty());
        assert!(discover_subtitles(&mkv).is_empty());
    }

    #[test]
    fn mp4_largesize_overflow_fails_closed_without_panic() {
        let dir = tempdir().unwrap();
        let huge = (u64::MAX - 10).to_be_bytes();

        // Top-level largesize overflow after ftyp.
        let mut top = Vec::new();
        top.extend_from_slice(&16u32.to_be_bytes());
        top.extend_from_slice(b"ftyp");
        top.extend_from_slice(b"isom\0\0\0\0");
        top.extend_from_slice(&1u32.to_be_bytes());
        top.extend_from_slice(b"moov");
        top.extend_from_slice(&huge);
        let top_path = dir.path().join("top_overflow.mp4");
        std::fs::write(&top_path, &top).unwrap();
        assert!(probe_container_embedded_subtitles(&top_path).is_empty());

        // Inside moov as second child box (pos = 20, total wraps past data.len()).
        let mut moov_payload = Vec::new();
        moov_payload.extend_from_slice(&20u32.to_be_bytes());
        moov_payload.extend_from_slice(b"mvhd");
        moov_payload.extend_from_slice(&[0u8; 12]);
        moov_payload.extend_from_slice(&1u32.to_be_bytes());
        moov_payload.extend_from_slice(b"trak");
        moov_payload.extend_from_slice(&huge);
        let mut nested = Vec::new();
        nested.extend_from_slice(&16u32.to_be_bytes());
        nested.extend_from_slice(b"ftyp");
        nested.extend_from_slice(b"isom\0\0\0\0");
        nested.extend_from_slice(&((8 + moov_payload.len()) as u32).to_be_bytes());
        nested.extend_from_slice(b"moov");
        nested.extend_from_slice(&moov_payload);
        let nested_path = dir.path().join("nested_overflow.mp4");
        std::fs::write(&nested_path, &nested).unwrap();
        assert!(probe_container_embedded_subtitles(&nested_path).is_empty());
        assert!(read_mp4_box(&moov_payload, 20).is_none());
    }

    #[test]
    fn mkv_and_mp4_emit_zero_based_container_stream_index() {
        let dir = tempdir().unwrap();

        // MKV with 3 TrackEntry blocks: video (#1), audio (#2), subtitle (#3) -> stream_index == 2.
        fn mkv_entry(track_num: u8, track_type: u8, extra: &[u8]) -> Vec<u8> {
            let mut body = vec![0xD7, 0x81, track_num, 0x83, 0x81, track_type];
            body.extend_from_slice(extra);
            let mut out = vec![0xAE, 0x80 | (body.len() as u8)];
            out.extend_from_slice(&body);
            out
        }
        let mut mkv = vec![0x1A, 0x45, 0xDF, 0xA3, 0x80];
        mkv.extend_from_slice(&mkv_entry(1, 0x01, &[]));
        mkv.extend_from_slice(&mkv_entry(2, 0x02, &[]));
        mkv.extend_from_slice(&mkv_entry(
            3,
            0x11,
            &[0x22, 0xB5, 0x9C, 0x83, b'e', b'n', b'g'],
        ));
        let mkv_path = dir.path().join("three_tracks.mkv");
        std::fs::write(&mkv_path, &mkv).unwrap();
        let mkv_tracks = probe_container_embedded_subtitles(&mkv_path);
        assert_eq!(mkv_tracks.len(), 1);
        assert_eq!(mkv_tracks[0].stream_index, 2);

        // MP4 with 3 trak boxes: track_ID 1 (vide), 2 (soun), 3 (sbtl) -> stream_index == 2.
        fn mp4_box(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
            let len = (8 + payload.len()) as u32;
            let mut out = Vec::with_capacity(len as usize);
            out.extend_from_slice(&len.to_be_bytes());
            out.extend_from_slice(tag);
            out.extend_from_slice(payload);
            out
        }
        fn mp4_trak(track_id: u32, handler: &[u8; 4]) -> Vec<u8> {
            let mut tkhd = vec![0u8; 20];
            tkhd[12..16].copy_from_slice(&track_id.to_be_bytes());
            let mut hdlr = vec![0u8; 16];
            hdlr[8..12].copy_from_slice(handler);
            let mut trak = mp4_box(b"tkhd", &tkhd);
            trak.extend_from_slice(&mp4_box(b"mdia", &mp4_box(b"hdlr", &hdlr)));
            mp4_box(b"trak", &trak)
        }
        let mut moov_body = mp4_trak(1, b"vide");
        moov_body.extend_from_slice(&mp4_trak(2, b"soun"));
        moov_body.extend_from_slice(&mp4_trak(3, b"sbtl"));
        let mut mp4 = mp4_box(b"ftyp", b"isom\0\0\0\0");
        mp4.extend_from_slice(&mp4_box(b"moov", &moov_body));
        let mp4_path = dir.path().join("three_tracks.mp4");
        std::fs::write(&mp4_path, &mp4).unwrap();
        let mp4_tracks = probe_container_embedded_subtitles(&mp4_path);
        assert_eq!(mp4_tracks.len(), 1);
        assert_eq!(mp4_tracks[0].stream_index, 2);
    }

    #[test]
    fn webvtt_mmss_validation_srt_whitespace_split_and_monotonic_format() {
        assert!(validate_subtitle_content(
            "WEBVTT\n\n00:01.000 --> 00:03.500\nHi\n",
            SidecarSubtitleFormat::Vtt
        )
        .is_ok());
        assert!(validate_subtitle_content(
            "WEBVTT\n\n100:01:02.345 --> 100:01:04.000\nLong\n",
            SidecarSubtitleFormat::Vtt
        )
        .is_ok());
        assert!(validate_subtitle_content(
            "WEBVTT\n\n00:01,000 --> 00:03,500\nComma\n",
            SidecarSubtitleFormat::Vtt
        )
        .is_err());

        // Whitespace-only blank separator line between SRT cues.
        let srt = "1\n00:00:01,000 --> 00:00:02,000\nFirst\n   \n2\n00:00:03,000 --> 00:00:04,000\nSecond\n";
        let cues = parse_srt_cues(srt);
        assert_eq!(cues.len(), 2);
        assert_eq!(cues[0].lines, vec!["First"]);
        assert_eq!(cues[1].lines, vec!["Second"]);

        // Monotonic numbering when an empty cue is skipped.
        let formatted = format_srt_cues(&[
            SrtCue {
                index: 1,
                start_ms: 1000,
                end_ms: 2000,
                trailing: String::new(),
                lines: Vec::new(),
            },
            cues[1].clone(),
        ]);
        assert!(formatted.starts_with("1\n00:00:03,000 --> 00:00:04,000\nSecond\n"));

        // Binary VobSub .sub rejected while text MicroDVD .sub accepted.
        let decoded_bin =
            decode_subtitle_bytes_to_utf8(&[0x00, 0x00, 0x01, 0xBA, 0x44, 0x00, 0x04], None)
                .unwrap();
        assert!(
            validate_subtitle_content(&decoded_bin.content, SidecarSubtitleFormat::Sub).is_err()
        );
        assert!(
            validate_subtitle_content("{25}{100}Hello world\n", SidecarSubtitleFormat::Sub).is_ok()
        );
    }

    #[cfg(unix)]
    #[test]
    fn exdev_sidecar_move_rejects_symlink_and_preserves_hardlink_sibling() {
        use std::os::unix::fs::MetadataExt;
        let dir = tempdir().unwrap();
        let outside = dir.path().join("outside.srt");
        std::fs::write(&outside, b"keep-me").unwrap();
        let new_video = dir.path().join("New.mkv");
        std::fs::write(&new_video, b"video").unwrap();
        let src = dir.path().join("Old.en.srt");
        std::fs::write(&src, b"new-content").unwrap();

        // Symlink destination must fail closed leaving external file untouched.
        let symlink_dest = dir.path().join("New.en.srt");
        std::os::unix::fs::symlink(&outside, &symlink_dest).unwrap();
        assert!(move_sidecar_file(&src, &symlink_dest, &new_video, true).is_err());
        assert_eq!(std::fs::read_to_string(&outside).unwrap(), "keep-me");
        assert!(src.exists());
        std::fs::remove_file(&symlink_dest).unwrap();

        // Hardlinked destination must be replaced with a new inode leaving sibling intact.
        let sibling = dir.path().join("seed-sibling.en.srt");
        std::fs::write(&sibling, b"seed-original").unwrap();
        std::fs::hard_link(&sibling, &symlink_dest).unwrap();
        let old_ino = symlink_dest.metadata().unwrap().ino();
        move_sidecar_file(&src, &symlink_dest, &new_video, true).unwrap();
        assert!(!src.exists());
        assert_ne!(symlink_dest.metadata().unwrap().ino(), old_ino);
        assert_eq!(
            std::fs::read_to_string(&symlink_dest).unwrap(),
            "new-content"
        );
        assert_eq!(std::fs::read_to_string(&sibling).unwrap(), "seed-original");
    }
}
