//! A bounded subset of the custom selectors used by Monarr's MP4 presets.
//! A missing format permits the next "/" choice. An ambiguous or incompatible
//! match must go back to the external adapter with the original expression.
use super::{ItagSelector, NativePlayerMetadata, NativeStreamFormat, SelectedStreams};
use monarr_core::{MonarrError, Result};

pub struct FormatSelector(Vec<Choice>);

struct Choice {
    first: Alternatives,
    audio: Option<Alternatives>,
}

struct Alternatives(Vec<Term>);

struct Term {
    kind: Kind,
    worst: bool,
    index: usize,
    filters: Vec<Filter>,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    Id(u32),
    Video,
    AnyVideo,
    Audio,
    Combined,
}

enum Filter {
    Text {
        field: TextField,
        op: TextOp,
        negate: bool,
        value: String,
    },
    Number {
        field: Field,
        op: Comparison,
        include_missing: bool,
        value: u64,
    },
}

enum TextField {
    Extension,
    AudioCodec,
    VideoCodec,
}

enum TextOp {
    Equal,
    Prefix,
    Suffix,
    Contains,
}

enum Field {
    Height,
    Width,
    Fps,
    AudioChannels,
    FileSize,
}

enum Comparison {
    Less,
    AtMost,
    Equal,
    Unequal,
    AtLeast,
    Greater,
}

// yt-dlp reads raw thresholds as floating-point and rounds scaled sizes
// to the nearest byte, ties to even. Only compare exact integer thresholds.
fn threshold(raw: &str, field: &Field) -> Option<u64> {
    const MAX_EXACT: u64 = (1 << 53) - 1;
    if raw.bytes().all(|b| b.is_ascii_digit()) {
        return raw.parse().ok().filter(|&n| n <= MAX_EXACT);
    }
    if !matches!(field, Field::FileSize) {
        return None;
    }
    let (number, unit) = raw.split_at(raw.find(|c: char| c.is_ascii_alphabetic())?);
    if !number.starts_with(|c: char| c.is_ascii_digit())
        || !number.ends_with(|c: char| c.is_ascii_digit())
    {
        return None;
    }
    let letter = unit.as_bytes()[0];
    let power = b"KMGTPE"
        .iter()
        .position(|&b| b == letter.to_ascii_uppercase())?
        + 1;
    // In the reference, KB is decimal, kB and KiB are binary.
    let base: f64 = match (&unit[1..], letter.is_ascii_lowercase()) {
        ("i" | "iB", false) | ("" | "B", true) => 1024.0,
        ("" | "B", false) | ("b", _) => 1000.0,
        _ => return None,
    };
    let bytes = (number.parse::<f64>().ok()? * base.powi(power as i32)).round_ties_even();
    (bytes <= MAX_EXACT as f64).then_some(bytes as u64)
}

impl TextField {
    fn read<'a>(&self, f: &'a NativeStreamFormat) -> Option<&'a str> {
        match self {
            Self::Extension => {
                let mime = f.mime_type.split(';').next()?.trim();
                if mime.eq_ignore_ascii_case("video/mp4") {
                    Some("mp4")
                } else if mime.eq_ignore_ascii_case("audio/mp4") {
                    Some("m4a")
                } else if mime.eq_ignore_ascii_case("video/webm")
                    || mime.eq_ignore_ascii_case("audio/webm")
                {
                    Some("webm")
                } else {
                    None
                }
            }
            Self::AudioCodec if !f.is_progressive && !f.is_audio => Some("none"),
            Self::VideoCodec if !f.is_progressive && !f.is_video => Some("none"),
            Self::AudioCodec | Self::VideoCodec => {
                let index = usize::from(matches!(self, Self::AudioCodec) && f.is_progressive);
                f.codecs
                    .split(',')
                    .nth(index)
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
            }
        }
    }
}

impl Filter {
    fn parse(raw: &str) -> Option<Self> {
        let raw = raw.trim();
        let (field, rest) = raw.split_at(raw.find(['<', '>', '=', '^', '$', '*', '!'])?);
        let field = field.trim_end();
        if matches!(field, "ext" | "vcodec" | "acodec") {
            let negate = rest.starts_with('!');
            let rest = rest.strip_prefix('!').unwrap_or(rest).trim_start();
            let (op, value) = [
                ("=", TextOp::Equal),
                ("^=", TextOp::Prefix),
                ("$=", TextOp::Suffix),
                ("*=", TextOp::Contains),
            ]
            .into_iter()
            .find_map(|(s, op)| Some((op, rest.strip_prefix(s)?.trim())))?;
            if value.is_empty()
                || !value.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-'))
                // A numeric equality uses the reference's numeric grammar.
                || (matches!(op, TextOp::Equal) && value.starts_with(|c: char| c.is_ascii_digit()))
            {
                return None;
            }
            return Some(Self::Text {
                field: match field {
                    "ext" => TextField::Extension,
                    "acodec" => TextField::AudioCodec,
                    _ => TextField::VideoCodec,
                },
                op,
                negate,
                value: value.into(),
            });
        }
        let field = match field {
            "height" => Field::Height,
            "width" => Field::Width,
            "fps" => Field::Fps,
            "audio_channels" => Field::AudioChannels,
            "filesize" => Field::FileSize,
            _ => return None,
        };
        let (op, value) = [
            ("<=", Comparison::AtMost),
            (">=", Comparison::AtLeast),
            ("!=", Comparison::Unequal),
            ("<", Comparison::Less),
            (">", Comparison::Greater),
            ("=", Comparison::Equal),
        ]
        .into_iter()
        .find_map(|(s, op)| Some((op, rest.strip_prefix(s)?.trim())))?;
        let include_missing = value.starts_with('?');
        let value = threshold(
            value.strip_prefix('?').unwrap_or(value).trim_start(),
            &field,
        )?;
        Some(Self::Number {
            field,
            op,
            include_missing,
            value,
        })
    }

    fn matches(&self, f: &NativeStreamFormat) -> Result<bool> {
        Ok(match self {
            Self::Text {
                field,
                op,
                negate,
                value,
            } => {
                // Missing metadata must never satisfy a negative text filter.
                let actual = field.read(f).ok_or_else(defer)?;
                let matched = match op {
                    TextOp::Equal => actual == value,
                    TextOp::Prefix => actual.starts_with(value),
                    TextOp::Suffix => actual.ends_with(value),
                    TextOp::Contains => actual.contains(value),
                };
                matched != *negate
            }
            Self::Number {
                field,
                op,
                value,
                include_missing,
            } => {
                let actual = match field {
                    Field::Height => f.height.map(u64::from),
                    Field::Width => f.width.map(u64::from),
                    // Some direct formats use one as an unknown-FPS marker.
                    Field::Fps => f.fps.filter(|n| *n > 1).map(u64::from),
                    Field::AudioChannels => f.audio_channels.map(u64::from),
                    Field::FileSize => f.content_length,
                };
                actual.map_or(*include_missing, |v| match op {
                    Comparison::Less => v < *value,
                    Comparison::AtMost => v <= *value,
                    Comparison::Equal => v == *value,
                    Comparison::Unequal => v != *value,
                    Comparison::AtLeast => v >= *value,
                    Comparison::Greater => v > *value,
                })
            }
        })
    }
}

fn defer() -> MonarrError {
    MonarrError::Parse("YouTube selector needs complete, unambiguous format metadata".into())
}

impl Term {
    fn parse(raw: &str) -> Option<Self> {
        let mut parts = raw.trim().split('[');
        let name = parts.next()?.trim();
        let (kind, worst, index) = if name.starts_with(|c: char| c.is_ascii_digit()) {
            if name.starts_with('0') {
                return None;
            }
            (Kind::Id(name.parse().ok()?), false, 0)
        } else {
            let (name, rank) = name.split_once('.').unwrap_or((name, "1"));
            if rank.starts_with('0') || !rank.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            let index = usize::from(rank.parse::<u16>().ok()?) - 1;
            let suffix = ["best", "worst", "b", "w"]
                .into_iter()
                .find_map(|prefix| name.strip_prefix(prefix))?;
            let kind = match suffix {
                "" => Kind::Combined,
                "v" | "video" => Kind::Video,
                "v*" | "video*" => Kind::AnyVideo,
                "a" | "audio" => Kind::Audio,
                _ => return None,
            };
            (kind, name.starts_with('w'), index)
        };
        let mut filters = Vec::new();
        for part in parts {
            if filters.len() == 8 {
                return None;
            }
            filters.push(Filter::parse(part.trim().strip_suffix(']')?)?);
        }
        Some(Self {
            kind,
            worst,
            index,
            filters,
        })
    }

    fn accepts(&self, format: &NativeStreamFormat) -> Result<bool> {
        for filter in &self.filters {
            if !filter.matches(format)? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn resolve<'a>(
        &self,
        meta: &'a NativePlayerMetadata,
    ) -> Result<Option<&'a NativeStreamFormat>> {
        let formats = meta
            .adaptive_formats
            .iter()
            .chain(&meta.progressive_formats);
        if let Kind::Id(id) = self.kind {
            let mut matches = formats.filter(|f| f.itag == id);
            let Some(format) = matches.next() else {
                return Ok(None);
            };
            if matches.next().is_some() {
                return Err(defer());
            }
            return Ok(self.accepts(format)?.then_some(format));
        }
        // With only one media type yt-dlp allows best/worst to select it.
        // Do not skip that possible match and pick a later alternative.
        if self.kind == Kind::Combined
            && (!formats.clone().any(|f| f.is_video) || !formats.clone().any(|f| f.is_audio))
        {
            return Err(defer());
        }
        let mut candidates = Vec::new();
        let mut family = None;
        for f in formats {
            let eligible = match self.kind {
                Kind::Video => !f.is_progressive && f.is_video,
                Kind::AnyVideo => f.is_video,
                Kind::Audio => !f.is_progressive && f.is_audio,
                Kind::Combined => f.is_progressive && f.is_video,
                Kind::Id(_) => unreachable!(),
            };
            if !eligible || !self.accepts(f)? {
                continue;
            }
            // A starred video selector ranks muxed and video-only streams
            // together. Only model the known AAC-vs-no-audio ordering.
            if self.kind == Kind::AnyVideo
                && f.is_progressive
                && !matches!(
                    TextField::AudioCodec.read(f),
                    Some("mp4a.40.2" | "mp4a.40.5" | "mp4a.40.29")
                )
            {
                return Err(defer());
            }
            // Comparing different codec families or tied tracks requires the
            // external sort policy. Never let the response order break a tie.
            let codec = f
                .codecs
                .split(['.', ','])
                .next()
                .filter(|s| !s.is_empty())
                .ok_or_else(defer)?;
            if family.replace(codec).is_some_and(|prev| prev != codec) {
                return Err(defer());
            }
            // For a common codec family, use the same precedence as the
            // YouTube extractor. Resolution means the shorter dimension,
            // including for portrait videos. Filters still use raw height.
            let resolution = if self.kind == Kind::Audio {
                0
            } else {
                let height = f.height.ok_or_else(defer)?;
                height.min(f.width.unwrap_or(height))
            };
            let rank = (
                f.quality_rank,
                resolution,
                f.fps.filter(|n| *n > 1),
                f.itag != 22,
                f.audio_channels,
                f.is_progressive,
                f.content_length,
                f.average_bitrate.unwrap_or(f.bitrate),
            );
            candidates.push((rank, f));
        }
        // yt-dlp indexes the filtered list from the best or worst end.
        // Partition in linear time and never use an itag to break a tie.
        if self.index >= candidates.len() {
            return Ok(None);
        }
        let index = if self.worst {
            self.index
        } else {
            candidates.len() - 1 - self.index
        };
        let (before, winner, after) = candidates.select_nth_unstable_by_key(index, |c| c.0);
        if before.iter().chain(after.iter()).any(|c| c.0 == winner.0) {
            return Err(defer());
        }
        Ok(Some(winner.1))
    }
}

// One level of grouping supports (video/video)+(audio/audio) without
// recursive parsing or expanding combinations. Group filters and comma
// lists are deliberately left to the external adapter.
fn split_level(raw: &str, separator: char) -> Option<Vec<&str>> {
    let mut parts = Vec::new();
    let mut start = 0;
    let mut grouped = false;
    for (offset, ch) in raw.char_indices() {
        match ch {
            '(' if !grouped => grouped = true,
            ')' if grouped => grouped = false,
            '(' | ')' => return None,
            _ if ch == separator && !grouped => {
                parts.push(&raw[start..offset]);
                start = offset + 1;
            }
            _ => {}
        }
    }
    parts.push(&raw[start..]);
    (!grouped).then_some(parts)
}

fn group(raw: &str) -> Option<&str> {
    let inner = raw.trim().strip_prefix('(')?.strip_suffix(')')?;
    (!inner.contains(['(', ')'])).then_some(inner)
}

impl Alternatives {
    fn parse(raw: &str) -> Option<Self> {
        group(raw)
            .unwrap_or(raw)
            .split('/')
            .map(Term::parse)
            .collect::<Option<_>>()
            .map(Self)
    }

    fn exact(&self) -> bool {
        matches!(&self.0[..], [term] if matches!(term.kind, Kind::Id(_)) && term.filters.is_empty())
    }

    fn resolve<'a>(
        &self,
        meta: &'a NativePlayerMetadata,
    ) -> Result<Option<(Kind, &'a NativeStreamFormat)>> {
        for term in &self.0 {
            if let Some(format) = term.resolve(meta)? {
                return Ok(Some((term.kind, format)));
            }
        }
        Ok(None)
    }
}

impl Choice {
    fn parse(raw: &str) -> Option<Self> {
        let terms = split_level(raw, '+')?;
        let first = Alternatives::parse(terms[0])?;
        let audio = match terms.as_slice() {
            [_] if first
                .0
                .iter()
                .all(|term| !matches!(term.kind, Kind::Video | Kind::AnyVideo)) =>
            {
                None
            }
            [_, second] => {
                let second = Alternatives::parse(second)?;
                if first
                    .0
                    .iter()
                    .any(|v| !matches!(v.kind, Kind::Video | Kind::AnyVideo | Kind::Id(_)))
                    || second.0.iter().any(|a| {
                        !matches!(a.kind, Kind::Audio | Kind::Id(_))
                            || first.0.iter().any(|v| v.kind == a.kind)
                    })
                {
                    return None;
                }
                Some(second)
            }
            _ => return None,
        };
        Some(Self { first, audio })
    }
}

impl FormatSelector {
    pub fn parse(raw: &str) -> Option<Self> {
        if raw.len() > 256
            || !raw.is_ascii()
            || raw.matches('/').count() >= 8
            || raw.bytes().any(|b| b.is_ascii_control() && b != b'\t')
        {
            return None;
        }
        let mut choices = Vec::new();
        for choice in split_level(raw, '/')? {
            if let Some(inner) = group(choice) {
                for branch in inner.split('/') {
                    choices.push(Choice::parse(branch)?);
                }
            } else {
                choices.push(Choice::parse(choice)?);
            }
        }
        Some(Self(choices))
    }

    pub fn prefers_audio(&self) -> bool {
        self.0[0].first.0[0].kind == Kind::Audio
    }

    pub fn supports_output(&self, audio_only: bool) -> bool {
        if audio_only {
            self.0.iter().any(|choice| {
                choice.audio.is_none()
                    && choice
                        .first
                        .0
                        .iter()
                        .any(|term| matches!(term.kind, Kind::Audio | Kind::Id(_)))
            })
        } else {
            self.0.iter().any(|choice| {
                choice.audio.is_some()
                    || choice.first.0.iter().any(|term| {
                        matches!(
                            term.kind,
                            Kind::Video | Kind::AnyVideo | Kind::Combined | Kind::Id(_)
                        )
                    })
            })
        }
    }

    pub fn select(&self, meta: &NativePlayerMetadata, audio_only: bool) -> Result<SelectedStreams> {
        let exact = self.0.len() == 1
            && self.0[0].first.exact()
            && self.0[0].audio.as_ref().is_none_or(Alternatives::exact);
        if meta.is_live || (!exact && !meta.complete_for_selection) {
            return Err(defer());
        }
        for choice in &self.0 {
            let Some((kind, first)) = choice.first.resolve(meta)? else {
                continue;
            };
            let audio = if let Some(term) = &choice.audio {
                let Some((_, second)) = term.resolve(meta)? else {
                    continue;
                };
                if kind == Kind::AnyVideo && first.is_progressive {
                    // yt-dlp requires both sides to match before discarding
                    // duplicate audio in its default single-stream mode.
                    ItagSelector {
                        first: second.itag,
                        audio: None,
                    }
                    .select(meta, true)?;
                    None
                } else {
                    Some(second.itag)
                }
            } else {
                None
            };
            return ItagSelector {
                first: first.itag,
                audio,
            }
            .select(meta, audio_only);
        }
        Err(MonarrError::Parse("no matching YouTube format".into()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domains::youtube_native_extractor::parse_innertube_player_response;
    use serde_json::json;

    #[test]
    fn selector_rejects_partial_or_over_budget_grammar() {
        for raw in [
            "",
            "18/",
            "/18",
            "137 + + 140",
            "137+140/18,22",
            "bestvideo*",
            "bv**+ba/b",
            "bv*+ba*/b",
            "((bv+ba))/b",
            "(bv+ba)[height<=720]/b",
            "(bv/)+ba",
            "(bv/ba)+140",
            "bv+(ba/137+140)",
            "(137/136)+(140/136)",
            "bv+(ba/140",
            "bv)+ba",
            "b.0",
            "wv.01+ba",
            "best.2.1",
            "b.65536",
            "best.18446744073709551616",
            "ba[ext=m4a].2",
            "137.2+140",
            "(137/136/135/134)+(140/139/138/141)/18/22",
            "bv[height<=720]+ba/b[unknown=1]",
            "bv[height<=]+ba",
            "best[height==720]",
            "best[height<=??720]",
            "best[height<=720?]",
            "best[width<=2K]",
            "best[filesize<1.5kiB]",
            "best[filesize<7.K]",
            "best[filesize<1.5.0MB]",
            "best[filesize<10240TiB]",
            "best[ext!!=webm]",
            "best[vcodec!?=none]",
            "best[acodec$=]",
            "best[vcodec~=avc.*]",
            "best[height<=720]trailing",
            "best[filesize<18446744073709551616]",
            "best[ext=mp4][fps<=30",
            "best+ba",
            "ba+bv",
            "18/18/18/18/18/18/18/18/18",
        ] {
            assert!(FormatSelector::parse(raw).is_none(), "{raw}");
        }
        assert!(FormatSelector::parse(&format!("best{}", "[fps=1]".repeat(9))).is_none());
        assert!(FormatSelector::parse(&format!("best{}", " ".repeat(253))).is_none());
    }

    #[test]
    fn selector_requires_complete_unambiguous_direct_formats_before_falling_back() {
        let payload = json!({
            "playabilityStatus": { "status": "OK" },
            "streamingData": {
                "formats": [{"itag": 18, "url": "https://rr1---sn-fixture.googlevideo.com/18", "mimeType": "video/mp4; codecs=\"avc1.4d, mp4a.40.2\"", "height":360}],
                "adaptiveFormats": [
                    {"itag":137, "url":"https://rr1---sn-fixture.googlevideo.com/v", "mimeType":"video/mp4; codecs=avc1.64", "height":1080},
                    {"itag":140, "url":"https://rr1---sn-fixture.googlevideo.com/a", "mimeType":"audio/mp4; codecs=mp4a.40.2", "bitrate":128000},
                    {"itag":139, "url":"https://rr1---sn-fixture.googlevideo.com/b", "mimeType":"audio/mp4; codecs=mp4a.40.2", "bitrate":48000}
                ]
            }
        });
        let select = |payload: &serde_json::Value| {
            let meta = parse_innertube_player_response("example1234", "fixture", payload).unwrap();
            FormatSelector::parse("bestvideo+bestaudio/18")
                .unwrap()
                .select(&meta, false)
        };
        assert!(
            matches!(select(&payload).unwrap(), SelectedStreams::SeparateAv { video, audio, .. } if video.itag == 137 && audio.itag == 140)
        );
        for (index, field, value) in [
            (1, "audioTrack", json!({"id":"en.1"})),
            (1, "isDrc", json!(true)),
            (1, "drmFamilies", json!(["protected"])),
            (1, "url", json!("http://cdn.example/a")),
            (2, "bitrate", json!(128000)),
            (2, "itag", json!(140)),
            (0, "url", json!(null)),
            (0, "height", json!(4294968016_u64)),
        ] {
            let mut changed = payload.clone();
            changed["streamingData"]["adaptiveFormats"][index][field] = value;
            assert!(select(&changed).is_err(), "{field}");
        }
        // An unrecognized container or absent codec must not satisfy a
        // negative filter or advance silently to the progressive fallback.
        for (mime, expression) in [
            ("video/unknown; codecs=avc1.64", "bv[ext!=webm]+140/18"),
            ("video/mp4", "bv[vcodec!^=vp]+140/18"),
            ("video/webm; codecs=vp9", "bv[ext!=mp4]+140/18"),
        ] {
            let mut changed = payload.clone();
            changed["streamingData"]["adaptiveFormats"][0]["mimeType"] = json!(mime);
            let meta = parse_innertube_player_response("example1234", "fixture", &changed).unwrap();
            let selector = FormatSelector::parse(expression).unwrap();
            assert!(selector.select(&meta, false).is_err(), "{mime}");
        }
        let mut live = payload.clone();
        live["videoDetails"] = json!({"isLiveContent":true, "isLive":true});
        assert!(select(&live).is_err());
        let mut partial = payload;
        partial["streamingData"]["dashManifestUrl"] = json!("https://example.invalid/manifest");
        assert!(select(&partial).is_err());
        let meta = parse_innertube_player_response("example1234", "fixture", &partial).unwrap();
        for expr in ["137[height>=720]+140", "(137/136)+140", "bv.2+ba/18"] {
            assert!(
                FormatSelector::parse(expr)
                    .unwrap()
                    .select(&meta, false)
                    .is_err(),
                "{expr}"
            );
        }
    }

    #[test]
    fn a_tied_rank_or_incompatible_first_match_never_advances_to_a_fallback() {
        let payload = json!({
            "playabilityStatus": {"status":"OK"},
            "streamingData": {
                "formats":[{"itag":18, "url":"https://rr1---sn-fixture.googlevideo.com/18", "mimeType":"video/mp4; codecs=\"avc1.4d, mp4a.40.2\"", "height":360}],
                "adaptiveFormats":[
                    {"itag":137, "url":"https://rr1---sn-fixture.googlevideo.com/137", "mimeType":"video/mp4; codecs=avc1.4d", "height":1080},
                    {"itag":247, "url":"https://rr1---sn-fixture.googlevideo.com/247", "mimeType":"video/webm; codecs=vp9", "height":720},
                    {"itag":139, "url":"https://rr1---sn-fixture.googlevideo.com/139", "mimeType":"audio/mp4; codecs=mp4a.40.2", "bitrate":48000},
                    {"itag":140, "url":"https://rr1---sn-fixture.googlevideo.com/140", "mimeType":"audio/mp4; codecs=mp4a.40.2", "bitrate":48000},
                    {"itag":141, "url":"https://rr1---sn-fixture.googlevideo.com/141", "mimeType":"audio/mp4; codecs=mp4a.40.2", "bitrate":128000}
                ]
            }
        });
        let meta = parse_innertube_player_response("example1234", "fixture", &payload).unwrap();
        for expr in [
            "137+(ba.2/141)/18",
            "137+wa/18",
            "(247/137)+140/18",
            "(bv.2/137)+141/18",
            "bv*+ba/18",
            "wv*[ext=mp4]+ba.2/18",
            "wv*[ext=mp4]+137/18",
        ] {
            assert!(
                FormatSelector::parse(expr)
                    .unwrap()
                    .select(&meta, false)
                    .is_err(),
                "{expr}"
            );
        }
        let selected = FormatSelector::parse("137+wa.3/18")
            .unwrap()
            .select(&meta, false)
            .unwrap();
        assert!(matches!(selected, SelectedStreams::SeparateAv { audio, .. } if audio.itag == 141));
    }

    // Offline reference: yt-dlp 2025.12.08, YouTube format sort fields,
    // build_format_selector on matching normalized synthetic format dictionaries.
    #[test]
    fn direct_format_choices_match_yt_dlp_reference() {
        let payload = json!({
            "playabilityStatus": {"status":"OK"},
            "streamingData": {
                "formats":[
                    {"itag":18, "url":"https://rr1---sn-fixture.googlevideo.com/18", "mimeType":"video/mp4; codecs=\"avc1.4d, mp4a.40.2\"", "quality":"medium", "width":640, "height":360, "fps":30, "audioChannels":2, "contentLength":"4000", "bitrate":800},
                    {"itag":22, "url":"https://rr1---sn-fixture.googlevideo.com/22", "mimeType":"video/mp4; codecs=\"avc1.4d, mp4a.40.2\"", "quality":"hd720", "width":1280, "height":720, "fps":30, "audioChannels":2, "contentLength":"8000", "bitrate":1200}
                ],
                "adaptiveFormats":[
                    {"itag":136, "url":"https://rr1---sn-fixture.googlevideo.com/136", "mimeType":"video/mp4; codecs=avc1.4d", "quality":"hd720", "width":1280, "height":720, "fps":30, "contentLength":"7000", "bitrate":1500},
                    {"itag":137, "url":"https://rr1---sn-fixture.googlevideo.com/137", "mimeType":"video/mp4; codecs=avc1.4d", "quality":"hd1080", "width":1080, "height":1920, "fps":30, "contentLength":"14000", "bitrate":4000},
                    {"itag":138, "url":"https://rr1---sn-fixture.googlevideo.com/138", "mimeType":"video/mp4; codecs=avc1.4d", "quality":"hd720", "width":1280, "height":720, "fps":60, "contentLength":"6000", "bitrate":1300},
                    {"itag":139, "url":"https://rr1---sn-fixture.googlevideo.com/139", "mimeType":"audio/mp4; codecs=mp4a.40.2", "quality":"tiny", "audioQuality":"AUDIO_QUALITY_MEDIUM", "audioChannels":2, "contentLength":"350", "bitrate":48000},
                    {"itag":140, "url":"https://rr1---sn-fixture.googlevideo.com/140", "mimeType":"audio/mp4; codecs=mp4a.40.2", "quality":"tiny", "audioQuality":"AUDIO_QUALITY_MEDIUM", "audioChannels":2, "contentLength":"600", "bitrate":128000},
                    {"itag":141, "url":"https://rr1---sn-fixture.googlevideo.com/141", "mimeType":"audio/mp4; codecs=mp4a.40.2", "quality":"tiny", "audioQuality":"AUDIO_QUALITY_MEDIUM", "audioChannels":6, "contentLength":"550", "bitrate":96000}
                ]
            }
        });
        let check = |data: &serde_json::Value, expression: &str, expected: &str| {
            let meta = parse_innertube_player_response("example1234", "fixture", data).unwrap();
            let audio_only = expected == "139" || expected == "140" || expected == "141";
            let selector = FormatSelector::parse(expression).unwrap();
            assert_eq!(selector.prefers_audio(), audio_only);
            assert!(selector.supports_output(audio_only));
            let actual = match selector.select(&meta, audio_only).unwrap() {
                SelectedStreams::SeparateAv { video, audio, .. } => {
                    format!("{}+{}", video.itag, audio.itag)
                }
                SelectedStreams::Progressive { stream, .. } => stream.itag.to_string(),
                SelectedStreams::AudioOnly { audio, .. } => audio.itag.to_string(),
            };
            assert_eq!(actual, expected, "{expression}");
        };
        for (expression, expected) in [
            ("b", "22"),
            ("worst", "18"),
            ("w.2", "22"),
            ("best.2", "18"),
            ("b.3/18", "18"),
            ("worstvideo+worstaudio", "136+139"),
            ("wv.2+wa.3", "138+141"),
            ("bv.2+ba.2/b", "138+140"),
            ("bestvideo.3+bestaudio.3", "136+139"),
            ("bv.4+ba/b", "22"),
            ("ba.2", "140"),
            ("worstaudio", "139"),
            ("(ba.4/wa.2)/best", "140"),
            ("bv.2[height<=720]+ba.2[audio_channels=2]/18", "136+139"),
            ("137[height<720]+140/18", "18"),
            ("137[height>=720]+140[ext=m4a]/18", "137+140"),
            ("(137/136)+(140/139)/18", "137+140"),
            ("(999/136)+(998/139)/18", "136+139"),
            ("(bv.4/bv.2)+(ba.4/ba.2)/18", "138+140"),
            ("(bv+ba)/b", "137+141"),
            ("(999+140)/18", "18"),
            ("(bv[height<720]/bv[height=720])+ba", "138+141"),
            ("137+(ba[ext=webm]/140)/18", "137+140"),
            ("bv.4+ba.4/(136+139)/18", "136+139"),
            ("best[height<720]", "18"),
            ("b[height>=720]", "22"),
            ("b[width=640]", "18"),
            ("18", "18"),
            ("999/22", "22"),
            ("137+140", "137+140"),
            ("999+140/136+140/18", "136+140"),
            ("bv+ba/b", "137+141"),
            ("bv*+ba/b", "137+141"),
            ("bestvideo*+bestaudio/best", "137+141"),
            ("bv*.2+ba/b", "138+141"),
            ("bv*.3+ba/b", "136+141"),
            ("bv*.4+ba/b", "22"),
            ("bv*.5+ba/22", "18"),
            ("bv*.6+ba/b", "22"),
            ("bv*[height<=720][ext=mp4]+ba/b", "138+141"),
            ("bv*[height<=360]+ba/b", "18"),
            ("bv*[acodec!=none]+ba/b", "22"),
            ("bv*[acodec!=none]+ba[ext=webm]/18", "18"),
            ("wv*+ba/b", "18"),
            ("worstvideo*+140/22", "18"),
            ("bv*[height=360]+999/22", "22"),
            ("(bv*.5/136)+ba/b", "18"),
            ("bv[height<=720][vcodec^=avc1]+ba[ext=m4a]/best", "138+141"),
            (
                "bv[width>=1280][fps>25][ext=mp4] + ba[acodec=mp4a.40.2] / b",
                "138+141",
            ),
            ("bv[filesize<7000][height!=1080]+140", "138+140"),
            ("bv[height<360]+ba/b[ext=mp4]", "22"),
            ("136+999/18", "18"),
            ("bestvideo[height=720]+139", "138+139"),
            ("ba", "141"),
            ("bestaudio[ext=m4a]/best", "141"),
            ("ba[filesize!=550]", "140"),
            ("ba[filesize<=550]", "141"),
            ("best[acodec^=mp4a][vcodec^=avc]", "22"),
            ("ba[audio_channels=2]", "140"),
            ("bv[acodec=none]+ba[vcodec=none]", "137+141"),
            ("bv[width>1280]+ba/b[height=360]", "18"),
            ("bv[ext!=webm]+ba[ext$=4a]/18", "137+141"),
            ("bv[ext!^=mp]+140/18", "18"),
            ("bv[vcodec*=vc1.]+ba[acodec$=40.2]", "137+141"),
            ("bv[vcodec!$=4d]+140/18", "18"),
            ("bv[acodec^=none]+ba[vcodec!=avc1]", "137+141"),
            ("ba[acodec!*=mp4]/139", "139"),
            ("best[ext^=mp][acodec!^=opus][vcodec!=vp9]", "22"),
            ("best[filesize<8K]", "18"),
            ("best[filesize<8k]", "22"),
            ("best[filesize<8KiB]", "22"),
            ("bv[filesize<13.9KB]+140", "138+140"),
            ("bv[filesize<13.9KiB]+140", "137+140"),
            ("b[filesize=7.9995K]/18", "22"),
            ("b[filesize<=0.007MB]/22", "18"),
            ("bv[height<=?720][fps <= ? 30]+140/18", "136+140"),
        ] {
            check(&payload, expression, expected);
        }
        let mut variant = payload.clone();
        let streams = &mut variant["streamingData"]["adaptiveFormats"];
        streams[1]["width"] = json!(720);
        streams[1]["quality"] = json!("hd720");
        check(&variant, "bv+140", "138+140");
        let mut variant = payload.clone();
        let streams = &mut variant["streamingData"]["adaptiveFormats"];
        streams.as_array_mut().unwrap().pop();
        streams[4]["contentLength"] = json!("320");
        check(&variant, "ba", "139");
        let streams = &mut variant["streamingData"]["adaptiveFormats"];
        streams[4]["contentLength"] = json!("600");
        streams[4]["audioQuality"] = json!("AUDIO_QUALITY_LOW");
        check(&variant, "ba", "139");
        let mut variant = payload.clone();
        let streams = &mut variant["streamingData"]["adaptiveFormats"];
        streams.as_array_mut().unwrap().drain(1..3);
        streams[0]["fps"] = json!(1);
        check(&variant, "bv[fps<=30]+140/18", "18");
        check(&variant, "bv[fps<=?30]+140/18", "136+140");
        let mut variant = payload.clone();
        let streams = &mut variant["streamingData"]["adaptiveFormats"];
        streams[1].as_object_mut().unwrap().remove("contentLength");
        check(&variant, "bv[filesize<1KiB]+140/18", "18");
        check(&variant, "bv[filesize<?1KiB]+140/18", "137+140");
        check(&variant, "bv[filesize!=?6000]+140/18", "137+140");
        let mut variant = payload.clone();
        // With equal video ranks and no explicit channel count, AAC ranks
        // above no audio even if the video-only file is larger.
        variant["streamingData"]["formats"][0]
            .as_object_mut()
            .unwrap()
            .remove("audioChannels");
        let streams = &mut variant["streamingData"]["adaptiveFormats"];
        streams[0]["quality"] = json!("medium");
        streams[0]["width"] = json!(640);
        streams[0]["height"] = json!(360);
        check(&variant, "bv*[height=360]+ba/b", "18");
        check(&variant, "wv*[height=360]+ba/b", "136+141");
        let mut variant = payload;
        let streams = &mut variant["streamingData"]["adaptiveFormats"];
        streams.as_array_mut().unwrap().remove(1);
        streams[1]["fps"] = json!(30);
        streams[1]["bitrate"] = json!(1600);
        check(&variant, "bv+140", "136+140");
    }
}
