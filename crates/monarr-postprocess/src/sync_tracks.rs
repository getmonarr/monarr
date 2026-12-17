//! Choose one unambiguous stream before decoding. Container track IDs and
//! FFmpeg's absolute stream indices can differ, so take the index and tags
//! from the same current, ordered inventory rather than the sidecar cache.
use crate::providers::is_text_subtitle_codec;
use crate::subtitles::{normalize_lang_code, parse_sidecar_filename, ParsedSidecarMetadata};
use monarr_core::{MonarrError, Result};
use serde::Deserialize;
use std::path::Path;
use tokio::sync::OnceCell;

const MAX_STREAMS: usize = 64;

#[derive(Default, Deserialize)]
#[serde(default)]
struct Tags {
    language: String,
    title: String,
    handler_name: String,
}

#[derive(Default, Deserialize)]
#[serde(default)]
struct Disposition {
    default: u8,
    forced: u8,
    hearing_impaired: u8,
    visual_impaired: u8,
    comment: u8,
    descriptions: u8,
    karaoke: u8,
    lyrics: u8,
    clean_effects: u8,
}

#[derive(Deserialize)]
struct Stream {
    index: u32,
    codec_type: String,
    #[serde(default)]
    codec_name: String,
    #[serde(default)]
    tags: Tags,
    #[serde(default)]
    disposition: Disposition,
}

fn invalid() -> MonarrError {
    MonarrError::Policy("missing or invalid sync stream inventory".into())
}

fn inventory(mut data: serde_json::Value) -> Result<Vec<Stream>> {
    let rows = data
        .get_mut("streams")
        .filter(|v| {
            v.as_array()
                .is_some_and(|a| (1..=MAX_STREAMS).contains(&a.len()))
        })
        .ok_or_else(invalid)?;
    let streams: Vec<Stream> = serde_json::from_value(rows.take()).map_err(|_| invalid())?;
    for (i, s) in streams.iter().enumerate() {
        if s.index as usize != i
            || s.tags.language.len() > 64
            || s.tags.title.len() > 1024
            || s.tags.handler_name.len() > 1024
        {
            return Err(invalid());
        }
    }
    Ok(streams)
}

async fn inspect(video: &Path, ffprobe: &Path) -> Result<Vec<Stream>> {
    let path = video.to_owned();
    let native = tokio::task::spawn_blocking(move || {
        if let Some(data) = monarr_probe::probe(&path)? {
            return Ok(Some(data));
        }
        let header = monarr_probe::probe_header(&path)?;
        // The MP4 header currently lacks dispositions and handler titles.
        Ok::<_, std::io::Error>(
            header
                .partial
                .filter(|v| v["format"]["format_name"] == "matroska,webm"),
        )
    })
    .await
    .map_err(|e| MonarrError::Internal(e.to_string()))??;
    if let Some(data) = native {
        return inventory(data);
    }
    let output = monarr_probe::ffprobe(ffprobe, video, monarr_probe::Profile::Metadata)
        .await
        .map_err(|_| invalid())?;
    if !output.status.success() {
        return Err(invalid());
    }
    inventory(serde_json::from_slice(&output.stdout).map_err(|_| invalid())?)
}

#[derive(Clone, Copy, PartialEq, Eq)]
pub(super) enum Kind {
    Audio,
    Text,
}

fn choose<'a>(
    streams: &'a [Stream],
    sidecar: Option<&ParsedSidecarMetadata>,
    kind: Kind,
    explicit: Option<u32>,
) -> Result<Option<&'a Stream>> {
    let language = sidecar
        .and_then(|s| s.language.as_deref())
        .filter(|s| *s != "und");
    let forced = sidecar.is_some_and(|s| s.forced);
    let hi = sidecar.is_some_and(|s| s.hearing_impaired);
    let mut best = None;
    let mut tied = false;
    for stream in streams {
        let flags = &stream.disposition;
        let tag = &stream.tags;
        let title = format!("{} {}", tag.title, tag.handler_name).to_ascii_lowercase();
        if explicit.is_some_and(|i| stream.index != i)
            || flags.comment != 0
            || flags.karaoke != 0
            || flags.lyrics != 0
            || title.contains("commentary")
        {
            continue;
        }
        let is_hi = flags.hearing_impaired != 0
            || title.contains("sdh")
            || title.contains("hearing impaired");
        match kind {
            Kind::Audio => {
                if stream.codec_type != "audio"
                    || flags.visual_impaired != 0
                    || flags.descriptions != 0
                    || flags.clean_effects != 0
                    || title.contains("audio description")
                    || title.contains("descriptive audio")
                {
                    continue;
                }
            }
            Kind::Text => {
                let is_forced =
                    flags.forced != 0 || title.contains("forced") || title.contains("signs");
                if stream.codec_type != "subtitle"
                    || !is_text_subtitle_codec(&stream.codec_name)
                    || is_forced != forced
                {
                    continue;
                }
            }
        }
        // A unique matching language outranks an unrelated default. For a
        // translation with no matching language, use a sole or default track.
        let rank = (
            language.is_some_and(|lang| normalize_lang_code(&tag.language) == lang),
            kind == Kind::Text && hi == is_hi,
            flags.default != 0,
        );
        if best.is_none_or(|(previous, _)| rank > previous) {
            best = Some((rank, stream));
            tied = false;
        } else if best.is_some_and(|(previous, _)| rank == previous) {
            tied = true;
        }
    }
    if tied {
        return Err(MonarrError::Policy("ambiguous sync streams".into()));
    }
    Ok(best.map(|(_, stream)| stream))
}

// Per-sync scope. Reuse one inventory across reference and audio fallback,
// with all I/O inside the sync timeout and shared transcode admission.
pub(super) struct Selection<'a> {
    video: &'a Path,
    ffprobe: &'a Path,
    sidecar: Option<ParsedSidecarMetadata>,
    streams: OnceCell<Vec<Stream>>,
}

impl<'a> Selection<'a> {
    pub(super) fn new(video: &'a Path, sidecar: &Path, ffprobe: &'a Path) -> Self {
        let metadata = video
            .file_stem()
            .and_then(|s| s.to_str())
            .and_then(|stem| parse_sidecar_filename(stem, sidecar.file_name()?.to_str()?));
        Self {
            video,
            ffprobe,
            sidecar: metadata,
            streams: OnceCell::new(),
        }
    }

    async fn streams(&self) -> Result<&[Stream]> {
        self.streams
            .get_or_try_init(|| inspect(self.video, self.ffprobe))
            .await
            .map(Vec::as_slice)
    }

    pub(super) async fn audio(&self, index: Option<u32>) -> Result<u32> {
        choose(
            self.streams().await?,
            self.sidecar.as_ref(),
            Kind::Audio,
            index,
        )?
        .map(|s| s.index)
        .ok_or_else(|| MonarrError::Policy("no eligible sync audio stream".into()))
    }

    pub(super) async fn reference(&self) -> Result<Option<(u32, &str)>> {
        Ok(choose(
            self.streams().await?,
            self.sidecar.as_ref(),
            Kind::Text,
            None,
        )?
        .map(|s| (s.index, s.tags.language.as_str())))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn language_ties_need_a_default_or_explicit_index() {
        let streams = inventory(json!({"streams":[
            {"index":0, "codec_type":"audio", "tags":{"language":"eng"}, "disposition":{"default":1}},
            {"index":1, "codec_type":"audio", "tags":{"language":"spa"}},
            {"index":2, "codec_type":"audio", "tags":{"language":"es-MX"}},
            {"index":3, "codec_type":"audio", "tags":{"language":"spa","title":"Commentary"}, "disposition":{"default":1}},
            {"index":4, "codec_type":"subtitle", "codec_name":"subrip", "tags":{"language":"spa"}},
            {"index":5, "codec_type":"subtitle", "codec_name":"ass", "tags":{"language":"es"}, "disposition":{"hearing_impaired":1}},
            {"index":6, "codec_type":"subtitle", "codec_name":"subrip", "tags":{"language":"eng"}, "disposition":{"forced":1}},
            {"index":7, "codec_type":"subtitle", "codec_name":"dvd_subtitle", "tags":{"language":"spa"}}
        ]})).unwrap();
        let sidecar = parse_sidecar_filename("A", "A.es-419.sdh.srt").unwrap();
        let pick =
            |kind, index| choose(&streams, Some(&sidecar), kind, index).map(|s| s.map(|s| s.index));
        assert!(pick(Kind::Audio, None).is_err());
        assert_eq!(pick(Kind::Audio, Some(2)).unwrap(), Some(2));
        assert_eq!(pick(Kind::Audio, Some(3)).unwrap(), None);
        assert_eq!(pick(Kind::Audio, Some(4)).unwrap(), None);
        assert_eq!(pick(Kind::Text, None).unwrap(), Some(5));
        assert_eq!(
            choose(&streams, None, Kind::Audio, None)
                .unwrap()
                .unwrap()
                .index,
            0
        );
        let forced = parse_sidecar_filename("A", "A.es.forced.srt").unwrap();
        assert_eq!(
            choose(&streams, Some(&forced), Kind::Text, None)
                .unwrap()
                .unwrap()
                .index,
            6
        );
        assert!(inventory(json!({"streams":[{"index":1,"codec_type":"audio"}]})).is_err());
        assert!(
            inventory(json!({"streams":vec![json!({"index":0,"codec_type":"audio"}); 65]}))
                .is_err()
        );
    }
}
