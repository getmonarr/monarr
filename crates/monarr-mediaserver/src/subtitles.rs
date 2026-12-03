use monarr_core::{MonarrError, Result};
use serde::{Deserialize, Serialize};
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Maximum permitted size for a sidecar subtitle file (4 MiB).
pub const MAX_SUBTITLE_BYTES: usize = 4 * 1024 * 1024;

/// Supported sidecar subtitle container formats.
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

/// Discovered sidecar subtitle track associated with a media file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SubtitleTrack {
    pub index: usize,
    pub language: Option<String>,
    pub format: SubtitleFormat,
    #[serde(skip)]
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

const SUBTITLE_MODIFIERS: &[&str] = &[
    "forced", "sdh", "cc", "hi", "default", "signs", "songs", "full",
];

fn is_modifier_token(token: &str) -> bool {
    let lower = token.to_ascii_lowercase();
    SUBTITLE_MODIFIERS.contains(&lower.as_str())
}

fn is_iso_lang_tag(token: &str) -> bool {
    if token.is_empty() || is_modifier_token(token) {
        return false;
    }
    let mut parts = token.split('-');
    let Some(primary) = parts.next() else {
        return false;
    };
    if !(2..=3).contains(&primary.len()) || !primary.bytes().all(|b| b.is_ascii_alphabetic()) {
        return false;
    }
    for subtag in parts {
        if !(2..=8).contains(&subtag.len()) || !subtag.bytes().all(|b| b.is_ascii_alphanumeric()) {
            return false;
        }
    }
    true
}

fn parse_subtitle_suffix(suffix: &str) -> Option<Option<String>> {
    if suffix.is_empty() {
        return Some(None);
    }
    let trimmed = suffix.strip_prefix('.')?;
    if trimmed.is_empty() {
        return None;
    }
    let tokens: Vec<&str> = trimmed.split('.').collect();
    let mut lang: Option<String> = None;
    for tok in tokens {
        if is_iso_lang_tag(tok) {
            if lang.is_none() {
                lang = Some(tok.to_ascii_lowercase());
            }
        } else if !is_modifier_token(tok) {
            return None;
        }
    }
    Some(lang)
}

/// Discover sidecar `.vtt` and `.srt` subtitle files alongside `media_path`.
///
/// Matches files in the same directory whose stem equals `media_path`'s stem or
/// extends it with `.{lang}` / `.{modifier}` suffixes (e.g. `Movie.en.vtt`,
/// `Movie.eng.forced.srt`, `Movie.srt`). Tracks are sorted deterministically.
pub fn discover_subtitles(media_path: &Path) -> Vec<SubtitleTrack> {
    let Some(media_stem) = media_path.file_stem().and_then(|s| s.to_str()) else {
        return Vec::new();
    };
    let parent = match media_path.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let Ok(entries) = std::fs::read_dir(parent) else {
        return Vec::new();
    };

    let mut found: Vec<(Option<String>, SubtitleFormat, String, PathBuf)> = Vec::new();

    for entry in entries.flatten() {
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        let Some(ext) = path.extension().and_then(|e| e.to_str()) else {
            continue;
        };
        let format = match ext.to_ascii_lowercase().as_str() {
            "vtt" => SubtitleFormat::Vtt,
            "srt" => SubtitleFormat::Srt,
            _ => continue,
        };
        let Some(cand_stem) = path.file_stem().and_then(|s| s.to_str()) else {
            continue;
        };
        let Some(suffix) = cand_stem.strip_prefix(media_stem) else {
            continue;
        };
        let Some(language) = parse_subtitle_suffix(suffix) else {
            continue;
        };
        let fname = path
            .file_name()
            .and_then(|n| n.to_str())
            .unwrap_or_default()
            .to_string();
        found.push((language, format, fname, path));
    }

    found.sort_by(|a, b| {
        a.0.as_deref()
            .unwrap_or("")
            .cmp(b.0.as_deref().unwrap_or(""))
            .then_with(|| a.1.cmp(&b.1))
            .then_with(|| a.2.cmp(&b.2))
    });

    found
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

/// Read a subtitle file enforcing the `MAX_SUBTITLE_BYTES` (4 MiB) memory cap.
pub fn read_subtitle_bounded(path: &Path) -> Result<String> {
    let file = File::open(path).map_err(|e| {
        if e.kind() == std::io::ErrorKind::NotFound {
            MonarrError::NotFound(format!("subtitle '{}' missing on disk", path.display()))
        } else {
            MonarrError::Io(e)
        }
    })?;
    let meta = file.metadata()?;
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

    let text = match String::from_utf8(buf) {
        Ok(s) => s,
        Err(e) => String::from_utf8_lossy(e.as_bytes()).into_owned(),
    };
    Ok(text.strip_prefix('\u{feff}').unwrap_or(&text).to_string())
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

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::tempdir;

    #[test]
    fn converts_srt_to_webvtt_preserving_commas_in_cue_text() {
        let srt = "\u{feff}1\r\n00:00:01,000 --> 00:00:04,500\r\nHello, world!\r\nSecond line, still comma.\r\n\r\n2\r\n0:00:05,250 --> 00:00:08,5\r\n42\r\n";
        let vtt = srt_to_webvtt(srt);
        assert!(vtt.starts_with("WEBVTT\n\n"));
        assert!(vtt.contains("00:00:01.000 --> 00:00:04.500\nHello, world!\nSecond line, still comma.\n"));
        assert!(vtt.contains("00:00:05.250 --> 00:00:08.500\n42\n"));
        assert!(!vtt.contains("\r"));
    }

    #[test]
    fn discovers_sidecars_and_enforces_4mib_cap() {
        let dir = tempdir().unwrap();
        let movie = dir.path().join("Movie.2025.mkv");
        std::fs::write(&movie, b"video").unwrap();
        std::fs::write(dir.path().join("Movie.2025.en.srt"), b"1\n00:00:00,000 --> 00:00:01,000\nhi\n").unwrap();
        std::fs::write(dir.path().join("Movie.2025.es.forced.vtt"), b"WEBVTT\n\n").unwrap();
        std::fs::write(dir.path().join("Movie.2025.srt"), b"1\n00:00:00,000 --> 00:00:01,000\nbase\n").unwrap();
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
}
