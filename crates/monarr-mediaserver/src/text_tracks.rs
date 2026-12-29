//! Browser text tracks. Only the authenticated media handle can supply
//! embedded cues. Public track IDs are independent of container stream IDs.
use std::{
    fs::File,
    path::{Path, PathBuf},
};

use monarr_core::{MonarrError, Result};
use monarr_postprocess::subtitles::{
    discover_all_sidecars, load_subtitle_as_vtt, read_subtitle_bounded, srt_to_webvtt,
    ParsedSidecarMetadata, SidecarSubtitleFormat as Format, SubtitleFormat, SubtitleTrack,
    SubtitleTrackInfo, MAX_SUBTITLE_BYTES,
};
use monarr_probe::decode::{ass_dialogue_text, subtitle_srt_from_file};
use serde_json::Value;

pub(super) struct Embedded {
    stream: u32,
    language: Option<String>,
}

/// Reuse the bounded header probe. Opening a full packet index for every
/// media-info request is unnecessary, especially on network storage.
pub(super) fn embedded(report: Option<&Value>) -> Vec<Embedded> {
    let Some(streams) = report.and_then(|r| r["streams"].as_array()) else {
        return Vec::new();
    };
    streams
        .iter()
        .filter_map(|s| {
            if s["codec_type"] != "subtitle"
                || !matches!(
                    s["codec_name"].as_str(),
                    Some("mov_text" | "subrip" | "webvtt" | "ass" | "ssa")
                )
            {
                return None;
            }
            Some(Embedded {
                stream: s["index"].as_u64()?.try_into().ok()?,
                language: s["tags"]["language"].as_str().map(str::to_owned),
            })
        })
        .collect()
}

fn embedded_from_file(handle: &mut File) -> Vec<Embedded> {
    let probe = monarr_probe::probe_verified_header(handle).ok();
    embedded(probe.as_ref().and_then(|h| h.partial.as_ref()))
}

enum Source {
    Sidecar(SubtitleTrack),
    Ass(PathBuf),
    Embedded(u32),
}

struct Track {
    language: Option<String>,
    format: SubtitleFormat,
    source: Source,
}

fn catalog(path: &Path, embedded: Vec<Embedded>) -> Vec<Track> {
    let mut sidecars = discover_all_sidecars(path);
    sidecars.retain(|t| {
        matches!(
            t.format,
            Format::Vtt | Format::Srt | Format::Ass | Format::Ssa
        )
    });
    // Preserve all existing SRT/VTT indices. Append styled and embedded text.
    fn order(t: &ParsedSidecarMetadata) -> (bool, &str, bool, &Path) {
        (
            matches!(t.format, Format::Ass | Format::Ssa),
            t.language.as_deref().unwrap_or_default(),
            t.format != Format::Vtt,
            t.path.as_path(),
        )
    }
    sidecars.sort_by(|a, b| order(a).cmp(&order(b)));
    let mut tracks: Vec<_> = sidecars
        .into_iter()
        .enumerate()
        .map(|(index, t)| {
            let format = if t.format == Format::Srt {
                SubtitleFormat::Srt
            } else {
                SubtitleFormat::Vtt
            };
            let source = if matches!(t.format, Format::Ass | Format::Ssa) {
                Source::Ass(t.path)
            } else {
                Source::Sidecar(SubtitleTrack {
                    index,
                    language: t.language.clone(),
                    format,
                    path: t.path,
                })
            };
            Track {
                language: t.language,
                format,
                source,
            }
        })
        .collect();
    tracks.extend(embedded.into_iter().map(|t| Track {
        language: t.language,
        format: SubtitleFormat::Vtt,
        source: Source::Embedded(t.stream),
    }));
    tracks
}

pub(super) async fn list(id: &str, path: PathBuf, mut handle: File) -> Vec<SubtitleTrackInfo> {
    let id = id.to_owned();
    tokio::task::spawn_blocking(move || infos(&id, &path, embedded_from_file(&mut handle)))
        .await
        .unwrap_or_default()
}

pub(super) fn infos(id: &str, path: &Path, embedded: Vec<Embedded>) -> Vec<SubtitleTrackInfo> {
    catalog(path, embedded)
        .into_iter()
        .enumerate()
        .map(|(index, t)| SubtitleTrackInfo {
            index,
            language: t.language,
            format: t.format,
            url: format!("/media/Videos/{id}/subtitles/{index}"),
        })
        .collect()
}

pub(super) fn load(index: usize, path: &Path, mut handle: File) -> Result<String> {
    let track = catalog(path, embedded_from_file(&mut handle))
        .into_iter()
        .nth(index)
        .ok_or_else(|| MonarrError::NotFound("subtitle track".into()))?;
    let result = match track.source {
        Source::Sidecar(t) => return load_subtitle_as_vtt(&t),
        Source::Ass(p) => ass_to_vtt(&read_subtitle_bounded(&p)?)?,
        Source::Embedded(stream) => {
            let srt =
                subtitle_srt_from_file(handle, stream, MAX_SUBTITLE_BYTES).map_err(|error| {
                    tracing::debug!(%error, "embedded subtitles unavailable");
                    MonarrError::Policy("invalid or oversized embedded subtitle".into())
                })?;
            let text = std::str::from_utf8(&srt)
                .map_err(|_| MonarrError::Policy("invalid subtitle text".into()))?;
            srt_to_webvtt(text)
        }
    };
    if result.len() > MAX_SUBTITLE_BYTES {
        return Err(MonarrError::Policy("subtitle byte limit exceeded".into()));
    }
    Ok(result)
}

fn ass_millis(field: &str) -> Option<u64> {
    let (h, rest) = field.trim().split_once(':')?;
    let (m, rest) = rest.split_once(':')?;
    let (s, f) = rest.split_once('.')?;
    let h = h.parse::<u64>().ok()?;
    let m = m.parse::<u64>().ok()?;
    let s = s.parse::<u64>().ok()?;
    if h >= 100 || m >= 60 || s >= 60 || !(1..=3).contains(&f.len()) {
        return None;
    }
    Some(((h * 60 + m) * 60 + s) * 1000 + f.parse::<u64>().ok()? * 10u64.pow(3 - f.len() as u32))
}

fn ass_to_vtt(raw: &str) -> Result<String> {
    use std::fmt::Write;
    let timestamp = |ms: u64| {
        format!(
            "{:02}:{:02}:{:02}.{:03}",
            ms / 3_600_000,
            ms / 60_000 % 60,
            ms / 1000 % 60,
            ms % 1000
        )
    };
    let invalid = || MonarrError::Policy("invalid ASS event".into());
    let mut vtt = String::from("WEBVTT\n\n");
    let mut events = false;
    // The usual ASS v4+ and SSA v4 dialogue field order.
    let (mut n, mut start, mut end) = (10, 1, 2);
    for line in raw.trim_start_matches('\u{feff}').lines().map(str::trim) {
        if line.starts_with('[') {
            events = line.eq_ignore_ascii_case("[events]");
            continue;
        }
        if !events {
            continue;
        }
        let Some((kind, fields)) = line.split_once(':') else {
            continue;
        };
        if kind.eq_ignore_ascii_case("format") {
            let names = fields
                .split(',')
                .map(str::trim)
                .take(33)
                .collect::<Vec<_>>();
            n = names.len();
            if n > 32 || !names.last().is_some_and(|s| s.eq_ignore_ascii_case("text")) {
                return Err(invalid());
            }
            start = names
                .iter()
                .position(|s| s.eq_ignore_ascii_case("start"))
                .ok_or_else(invalid)?;
            end = names
                .iter()
                .position(|s| s.eq_ignore_ascii_case("end"))
                .ok_or_else(invalid)?;
        } else if kind.eq_ignore_ascii_case("dialogue") {
            let values: Vec<_> = fields.splitn(n, ',').collect();
            if values.len() != n {
                return Err(invalid());
            }
            let from = ass_millis(values[start]).ok_or_else(invalid)?;
            let to = ass_millis(values[end]).ok_or_else(invalid)?;
            let text = ass_dialogue_text(values[n - 1]);
            if to <= from || text.trim().is_empty() {
                continue;
            }
            let _ = writeln!(
                vtt,
                "{} --> {}\n{}\n",
                timestamp(from),
                timestamp(to),
                text.trim()
            );
            if vtt.len() > MAX_SUBTITLE_BYTES {
                return Err(MonarrError::Policy("subtitle byte limit exceeded".into()));
            }
        }
    }
    if vtt == "WEBVTT\n\n" {
        return Err(invalid());
    }
    Ok(vtt)
}
