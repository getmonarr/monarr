//! Bounded MP3 and AAC M4B verification with native metadata and a full audio decode.
use serde_json::{Map, Value};
use std::io;
use std::path::Path;

const MAX_CHAPTERS: usize = 10_000;
const MAX_DURATION_SECS: f64 = 30.0 * 24.0 * 3600.0;
const CODEC_TOLERANCE_SEC: f64 = 0.15;
const CHAPTER_GAP_TOLERANCE_SEC: f64 = 0.005;
const MAX_NARRATOR_LEN: usize = 256;
const NARRATOR_TAG_KEYS: &[&str] = &[
    "narrator",
    "txxx:narrator",
    "----:com.apple.itunes:narrator",
    "©nrt",
];

/// Verified metadata and decoded duration for an MP3 or AAC M4B audio part.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct AudioPartProof {
    pub track: Option<u32>,
    pub total_tracks: Option<u32>,
    pub album: Option<String>,
    pub language: Option<String>,
    pub narrator: Option<String>,
    pub chapters: usize,
    pub duration_ms: u64,
}

#[derive(Debug, Clone, PartialEq)]
struct ParsedProbe {
    container: ContainerKind,
    track: Option<u32>,
    total_tracks: Option<u32>,
    album: Option<String>,
    language: Option<String>,
    narrator: Option<String>,
    chapter_bounds: Vec<(f64, f64)>,
    duration_sec: f64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ContainerKind {
    Mp3,
    Mov,
}

fn invalid_input(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, msg)
}

fn invalid_data(msg: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, msg)
}

fn parse_finite_f64(value: Option<&Value>) -> io::Result<f64> {
    let parsed = match value {
        Some(Value::String(s)) => s
            .trim()
            .parse::<f64>()
            .map_err(|_| invalid_data("invalid numeric metadata field"))?,
        Some(Value::Number(n)) => n
            .as_f64()
            .ok_or_else(|| invalid_data("invalid numeric metadata field"))?,
        _ => return Err(invalid_data("missing numeric metadata field")),
    };
    if !parsed.is_finite() {
        return Err(invalid_data("non-finite numeric metadata field"));
    }
    Ok(parsed)
}

fn parse_positive_u32_str(raw: &str) -> io::Result<u32> {
    let trimmed = raw.trim();
    if trimmed.is_empty() || !trimmed.bytes().all(|b| b.is_ascii_digit()) {
        return Err(invalid_data("invalid positive integer metadata field"));
    }
    let val = trimmed
        .parse::<u32>()
        .map_err(|_| invalid_data("integer metadata overflow"))?;
    if val == 0 {
        return Err(invalid_data("metadata integer must be positive"));
    }
    Ok(val)
}

fn parse_optional_positive_int(value: Option<&Value>) -> io::Result<()> {
    let Some(v) = value else {
        return Ok(());
    };
    let n = match v {
        Value::String(s) => s
            .trim()
            .parse::<u64>()
            .map_err(|_| invalid_data("invalid stream integer field"))?,
        Value::Number(n) => n
            .as_u64()
            .ok_or_else(|| invalid_data("invalid stream integer field"))?,
        _ => return Err(invalid_data("invalid stream integer field")),
    };
    if n == 0 {
        return Err(invalid_data("stream integer field must be positive"));
    }
    Ok(())
}

fn lookup_tag<'a>(tags: Option<&'a Map<String, Value>>, key: &str) -> io::Result<Option<&'a str>> {
    let Some(map) = tags else {
        return Ok(None);
    };
    let mut found: Option<&'a str> = None;
    for (k, v) in map {
        if !k.eq_ignore_ascii_case(key) {
            continue;
        }
        let s = v
            .as_str()
            .ok_or_else(|| invalid_data("non-string tag value"))?;
        if s.contains('\0') {
            return Err(invalid_data("null byte in tag value"));
        }
        let trimmed = s.trim();
        if trimmed.is_empty() {
            continue;
        }
        if let Some(prev) = found {
            if prev != trimmed {
                return Err(invalid_data("conflicting duplicate tag values"));
            }
        } else {
            found = Some(trimmed);
        }
    }
    Ok(found)
}

fn resolve_tag<'a>(
    primary: Option<&'a Map<String, Value>>,
    secondary: Option<&'a Map<String, Value>>,
    key: &str,
) -> io::Result<Option<&'a str>> {
    match (lookup_tag(primary, key)?, lookup_tag(secondary, key)?) {
        (Some(a), Some(b)) if a != b => Err(invalid_data("conflicting stream and format tags")),
        (Some(a), _) | (None, Some(a)) => Ok(Some(a)),
        (None, None) => Ok(None),
    }
}

fn parse_track_tags(
    format_tags: Option<&Map<String, Value>>,
    stream_tags: Option<&Map<String, Value>>,
) -> io::Result<(Option<u32>, Option<u32>)> {
    let raw_track = resolve_tag(format_tags, stream_tags, "track")?;
    let (track, slash_total) = match raw_track {
        Some(raw) => {
            if let Some((num, den)) = raw.split_once('/') {
                if den.contains('/') {
                    return Err(invalid_data("malformed track/total tag"));
                }
                let t = parse_positive_u32_str(num)?;
                let tot = parse_positive_u32_str(den)?;
                if t > tot {
                    return Err(invalid_data("track exceeds total tracks"));
                }
                (Some(t), Some(tot))
            } else {
                (Some(parse_positive_u32_str(raw)?), None)
            }
        }
        None => (None, None),
    };

    let explicit_total_a = resolve_tag(format_tags, stream_tags, "tracktotal")?
        .map(parse_positive_u32_str)
        .transpose()?;
    let explicit_total_b = resolve_tag(format_tags, stream_tags, "totaltracks")?
        .map(parse_positive_u32_str)
        .transpose()?;
    let explicit_total = match (explicit_total_a, explicit_total_b) {
        (Some(a), Some(b)) if a != b => return Err(invalid_data("conflicting total tracks tags")),
        (Some(a), _) | (None, Some(a)) => Some(a),
        (None, None) => None,
    };

    let total_tracks = match (slash_total, explicit_total) {
        (Some(a), Some(b)) if a != b => {
            return Err(invalid_data("track total mismatches explicit total"))
        }
        (Some(a), _) | (None, Some(a)) => Some(a),
        (None, None) => None,
    };

    if total_tracks.is_some() && track.is_none() {
        return Err(invalid_data("total tracks present without track number"));
    }
    if let (Some(t), Some(tot)) = (track, total_tracks) {
        if t > tot {
            return Err(invalid_data("track exceeds total tracks"));
        }
    }
    Ok((track, total_tracks))
}

fn parse_narrator_tag(
    format_tags: Option<&Map<String, Value>>,
    stream_tags: Option<&Map<String, Value>>,
) -> io::Result<Option<String>> {
    let mut narrator: Option<&str> = None;
    for &key in NARRATOR_TAG_KEYS {
        let Some(candidate) = resolve_tag(format_tags, stream_tags, key)? else {
            continue;
        };
        if candidate.len() > MAX_NARRATOR_LEN {
            return Err(invalid_data("narrator tag exceeds maximum length"));
        }
        if let Some(prev) = narrator {
            if prev != candidate {
                return Err(invalid_data("conflicting narrator tags"));
            }
        } else {
            narrator = Some(candidate);
        }
    }
    Ok(narrator.map(str::to_owned))
}

fn validate_container(format_obj: &Map<String, Value>) -> io::Result<ContainerKind> {
    let format_name = format_obj
        .get("format_name")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("missing format_name"))?;
    let mut is_mp3 = false;
    let mut is_mov = false;
    for part in format_name.split(',').map(str::trim) {
        if part == "mp3" {
            is_mp3 = true;
        } else if matches!(part, "mov" | "mp4" | "m4a") {
            is_mov = true;
        }
    }
    match (is_mp3, is_mov) {
        (true, false) => Ok(ContainerKind::Mp3),
        (false, true) => Ok(ContainerKind::Mov),
        _ => Err(invalid_data("unsupported container format")),
    }
}

fn is_attached_pic(stream: &Map<String, Value>) -> bool {
    stream
        .get("disposition")
        .and_then(Value::as_object)
        .and_then(|d| d.get("attached_pic"))
        .and_then(Value::as_i64)
        == Some(1)
}

fn parse_ffprobe_report(root: &Value) -> io::Result<ParsedProbe> {
    let obj = root
        .as_object()
        .ok_or_else(|| invalid_data("ffprobe output is not a JSON object"))?;
    let format_obj = obj
        .get("format")
        .and_then(Value::as_object)
        .ok_or_else(|| invalid_data("missing format object"))?;
    let container = validate_container(format_obj)?;

    let streams = obj
        .get("streams")
        .and_then(Value::as_array)
        .ok_or_else(|| invalid_data("missing streams array"))?;

    let mut audio_stream: Option<&Map<String, Value>> = None;
    for stream in streams {
        let s_obj = stream
            .as_object()
            .ok_or_else(|| invalid_data("stream entry is not an object"))?;
        let codec_type = s_obj
            .get("codec_type")
            .and_then(Value::as_str)
            .ok_or_else(|| invalid_data("missing stream codec_type"))?;
        match codec_type {
            "audio" => {
                if audio_stream.is_some() {
                    return Err(invalid_data("multiple audio streams are not allowed"));
                }
                audio_stream = Some(s_obj);
            }
            "video" if is_attached_pic(s_obj) => {}
            "data" | "subtitle" => {}
            _ => return Err(invalid_data("unsupported non-audio stream")),
        }
    }

    let audio = audio_stream.ok_or_else(|| invalid_data("missing audio stream"))?;
    let codec_name = audio
        .get("codec_name")
        .and_then(Value::as_str)
        .ok_or_else(|| invalid_data("missing audio codec_name"))?;
    match (container, codec_name) {
        (ContainerKind::Mp3, "mp3") | (ContainerKind::Mov, "aac") => {}
        _ => return Err(invalid_data("unsupported audio codec for container")),
    }
    parse_optional_positive_int(audio.get("sample_rate"))?;
    parse_optional_positive_int(audio.get("channels"))?;

    let stream_duration_raw = audio
        .get("duration")
        .filter(|v| !v.is_null() && v.as_str().map(str::trim) != Some("N/A"));
    let duration_sec = match stream_duration_raw {
        Some(v) => parse_finite_f64(Some(v))?,
        None => parse_finite_f64(format_obj.get("duration"))?,
    };
    if duration_sec <= 0.0 || duration_sec > MAX_DURATION_SECS {
        return Err(invalid_data("invalid audio duration"));
    }

    let mut chapter_bounds = Vec::new();
    if let Some(chapters_val) = obj.get("chapters").filter(|v| !v.is_null()) {
        let chapters = chapters_val
            .as_array()
            .ok_or_else(|| invalid_data("chapters field is not an array"))?;
        if chapters.len() > MAX_CHAPTERS {
            return Err(invalid_data("too many chapters"));
        }
        let mut prev_end = 0.0f64;
        for (idx, chap) in chapters.iter().enumerate() {
            let c_obj = chap
                .as_object()
                .ok_or_else(|| invalid_data("chapter entry is not an object"))?;
            let start = parse_finite_f64(c_obj.get("start_time"))?;
            let end = parse_finite_f64(c_obj.get("end_time"))?;
            if start < 0.0 || end <= start {
                return Err(invalid_data("invalid chapter time range"));
            }
            if idx > 0 && start < prev_end - CHAPTER_GAP_TOLERANCE_SEC {
                return Err(invalid_data("chapters are out of order or overlapping"));
            }
            if end > duration_sec + CODEC_TOLERANCE_SEC {
                return Err(invalid_data("chapter ends after audio stream"));
            }
            chapter_bounds.push((start, end));
            prev_end = end;
        }
    }

    let format_tags = format_obj.get("tags").and_then(Value::as_object);
    let stream_tags = audio.get("tags").and_then(Value::as_object);
    let (track, total_tracks) = parse_track_tags(format_tags, stream_tags)?;
    let album = resolve_tag(format_tags, stream_tags, "album")?.map(str::to_owned);
    let language = resolve_tag(stream_tags, format_tags, "language")?
        .filter(|lang| !lang.eq_ignore_ascii_case("und"))
        .map(str::to_owned);
    let narrator = parse_narrator_tag(format_tags, stream_tags)?;

    Ok(ParsedProbe {
        container,
        track,
        total_tracks,
        album,
        language,
        narrator,
        chapter_bounds,
        duration_sec,
    })
}

fn source_container(source: &Path) -> io::Result<ContainerKind> {
    let ext = source
        .extension()
        .and_then(|e| e.to_str())
        .ok_or_else(|| invalid_input("unsupported audio part file extension"))?;
    let expected = if ext.eq_ignore_ascii_case("mp3") {
        ContainerKind::Mp3
    } else if ext.eq_ignore_ascii_case("m4b") {
        ContainerKind::Mov
    } else {
        return Err(invalid_input("unsupported audio part file extension"));
    };
    Ok(expected)
}

fn verify_samples(probe: &ParsedProbe, samples: u64, rate: u32) -> io::Result<u64> {
    if samples == 0 || !(8000..=192000).contains(&rate) {
        return Err(invalid_data("empty audio output or invalid rate"));
    }
    let decoded_duration_sec = samples as f64 / f64::from(rate);
    if (decoded_duration_sec - probe.duration_sec).abs() > CODEC_TOLERANCE_SEC {
        return Err(invalid_data("decoded duration mismatches probed duration"));
    }
    let playable_duration = probe.duration_sec.min(decoded_duration_sec);
    for &(_, end) in &probe.chapter_bounds {
        if end > playable_duration + CODEC_TOLERANCE_SEC {
            return Err(invalid_data("chapter ends after decoded audio"));
        }
    }
    // Only the final catalog field uses milliseconds. Keep the sample clock
    // intact for all comparisons, including files with encoder priming.
    let rate = u64::from(rate);
    let ms = samples
        .checked_mul(1000)
        .and_then(|n| n.checked_add(rate / 2))
        .ok_or_else(|| invalid_data("invalid audio length"))?
        / rate;
    if ms == 0 {
        return Err(invalid_data("decoded audio duration is zero"));
    }
    Ok(ms)
}

fn mp3_samples(file: std::fs::File, cancel: &impl Fn() -> bool) -> anyhow::Result<(u64, u32)> {
    use anyhow::{ensure, Context};
    use symphonia::core::{
        codecs::{DecoderOptions, CODEC_TYPE_MP3},
        errors::Error,
        io::MediaSourceStream,
        probe::Hint,
    };
    let stream = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    hint.with_extension("mp3");
    let mut reader = symphonia::default::get_probe()
        .format(&hint, stream, &Default::default(), &Default::default())?
        .format;
    let [track] = reader.tracks() else {
        anyhow::bail!("expected exactly one MPEG audio track")
    };
    let id = track.id;
    let params = &track.codec_params;
    ensure!(params.codec == CODEC_TYPE_MP3, "expected Layer III audio");
    let rate = params.sample_rate.context("missing MP3 sample clock")?;
    let channels = params.channels.context("missing MP3 channel layout")?;
    // The complete frame walk in mp3::metadata has already checked the
    // Xing byte/frame counts. Decode untrimmed and subtract delay once.
    let trim =
        u64::from(params.delay.unwrap_or_default()) + u64::from(params.padding.unwrap_or_default());
    let mut decoder =
        symphonia::default::get_codecs().make(params, &DecoderOptions { verify: true })?;
    let mut samples = 0u64;
    let mut count = 0u64;
    loop {
        ensure!(!cancel(), "audio verification cancelled");
        let p = match reader.next_packet() {
            Ok(p) => p,
            Err(Error::IoError(e)) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        };
        count += 1;
        ensure!(
            p.track_id() == id
                && p.ts() == samples
                && count <= 4_000_000
                && p.data.len() <= 16 * 1024,
            "invalid MP3 packet timeline"
        );
        let pcm = decoder.decode(&p)?;
        let n = pcm.frames() as u64;
        ensure!(
            pcm.spec().rate == rate && pcm.spec().channels == channels && n > 0 && n == p.dur(),
            "unexpected MP3 decoder output"
        );
        samples = samples.checked_add(n).context("MP3 size overflow")?;
    }
    ensure!(
        decoder.finalize().verify_ok != Some(false),
        "MP3 verification failed"
    );
    Ok((
        samples.checked_sub(trim).context("invalid MP3 padding")?,
        rate,
    ))
}

fn m4b_samples(file: std::fs::File, cancel: &impl Fn() -> bool) -> anyhow::Result<(u64, u32)> {
    use crate::{audio::AudioDecoder, input::Input};
    use anyhow::{ensure, Context};
    let mut input = Input::open(file)?;
    ensure!(matches!(input, Input::Mp4(_)), "expected an MP4 audio book");
    let mut audio = input
        .tracks()
        .iter()
        .filter(|t| t.kind == containr::TrackKind::Audio);
    let t = audio.next().context("missing AAC track")?.clone();
    ensure!(
        audio.next().is_none() && t.codec().is_some_and(|c| &c.0 == b"mp4a"),
        "ambiguous AAC track"
    );
    let mut decoder = AudioDecoder::new(&t)?;
    let rate = decoder.rate;
    let mut end = 0i64;
    let mut packets = 0;
    for p in input.packets(t.id)? {
        let p = p?;
        let ticks = p
            .duration
            .filter(|&d| d > 0)
            .context("missing AAC packet duration")?;
        ensure!(
            !cancel() && p.index == packets && p.pts == end && (1..=1024 * 1024).contains(&p.size),
            "cancelled or invalid AAC packet"
        );
        decoder.send(input.read(&p)?, p.pts)?;
        while decoder.receive()?.is_some() {}
        packets += 1;
        end = end
            .checked_add(i64::try_from(ticks)?)
            .context("AAC clock overflow")?;
    }
    decoder.finish()?;
    while decoder.receive()?.is_some() {}
    ensure!(
        packets > 0 && packets == t.sample_count && decoder.frames > 0,
        "incomplete AAC audio"
    );
    let scale = |tick| -> anyhow::Result<u64> {
        Ok(u64::try_from(crate::clock::rescale(
            tick, t.timebase, rate,
        )?)?)
    };
    let timeline = scale(end)?;
    // The final AAC access unit can contain padding. It cannot cover missing audio.
    ensure!(
        decoder.samples >= timeline && decoder.samples - timeline <= 1024,
        "AAC frame count disagrees with timeline"
    );
    let playable = match t.edit_list.entries.as_slice() {
        [] => timeline,
        [edit]
            if edit.media_rate == 65536
                && edit.media_time >= 0
                && t.edit_list.movie_timescale > 0 =>
        {
            let start = scale(edit.media_time)?;
            let units = u128::from(t.edit_list.movie_timescale);
            let frames = u64::try_from(
                (u128::from(edit.segment_duration) * u128::from(rate) + units / 2) / units,
            )?;
            let available = timeline
                .checked_sub(start)
                .context("AAC edit starts past end")?;
            ensure!(
                frames <= available + u64::from(rate).div_ceil(t.edit_list.movie_timescale.into()),
                "AAC edit exceeds media length"
            );
            frames.min(available)
        }
        _ => anyhow::bail!("unsupported audiobook edit list"),
    };
    Ok((playable, rate))
}

pub(crate) fn decode_proof(
    mut file: std::fs::File,
    kind: &str,
    cancel: &impl Fn() -> bool,
) -> anyhow::Result<AudioPartProof> {
    use std::{
        io::Seek,
        time::{Duration, Instant},
    };
    let started = Instant::now();
    let report = crate::metadata_report(file.try_clone()?)
        .map_err(|_| invalid_data("unsupported or incomplete audio metadata"))?;
    anyhow::ensure!(
        !cancel() && started.elapsed() <= Duration::from_secs(15),
        "audio metadata deadline exceeded"
    );
    let probe = parse_ffprobe_report(&report)?;
    anyhow::ensure!(
        matches!(
            (kind, probe.container),
            ("mp3", ContainerKind::Mp3) | ("m4b", ContainerKind::Mov)
        ),
        "container format does not match source extension"
    );
    let deadline = Instant::now()
        + Duration::from_secs(((probe.duration_sec / 10.).ceil() as u64).clamp(30, 300));
    let stopped = || cancel() || Instant::now() >= deadline;
    file.rewind()?;
    let (samples, rate) = match probe.container {
        ContainerKind::Mp3 => mp3_samples(file, &stopped)?,
        ContainerKind::Mov => m4b_samples(file, &stopped)?,
    };
    let duration_ms = verify_samples(&probe, samples, rate)?;
    Ok(AudioPartProof {
        track: probe.track,
        total_tracks: probe.total_tracks,
        album: probe.album,
        language: probe.language,
        narrator: probe.narrator,
        chapters: probe.chapter_bounds.len(),
        duration_ms,
    })
}

/// Inspect the entire audio track on the same descriptor as its tags.
pub async fn inspect_native_audio_part(source: &Path) -> io::Result<AudioPartProof> {
    if !source.is_absolute() {
        return Err(invalid_input("audio part source must be an absolute path"));
    }
    let kind = match source_container(source)? {
        ContainerKind::Mp3 => "mp3",
        ContainerKind::Mov => "m4b",
    };
    serde_json::from_value(crate::evidence::collect(source, kind).await?)
        .map_err(|_| invalid_data("invalid native audiobook evidence"))
}

/// Retained for existing callers. Both legacy executable paths are ignored.
pub async fn inspect_audio_part(
    _ffprobe_bin: &Path,
    _ffmpeg_bin: &Path,
    source: &Path,
) -> io::Result<AudioPartProof> {
    inspect_native_audio_part(source).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    // Both samples contain one second of locally generated mono silence.
    // They exercise actual MP3 delay/padding and AAC edit lists with no helpers.
    #[tokio::test]
    async fn native_audiobook_checks_every_frame_and_rejects_truncation() {
        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("no-helper");
        for ext in ["mp3", "m4b"] {
            let source =
                Path::new(env!("CARGO_MANIFEST_DIR")).join(format!("tests/fixtures/silence.{ext}"));
            let proof = inspect_audio_part(&missing, &missing, &source)
                .await
                .unwrap_or_else(|e| panic!("{ext}: {e:#}"));
            assert_eq!(proof.duration_ms, 1000, "{ext}");
            assert_eq!((proof.track, proof.total_tracks), (Some(2), Some(3)));
            assert_eq!(proof.album.as_deref(), Some("Native Test"));
            let bad = dir.path().join(format!("bad.{ext}"));
            let data = std::fs::read(&source).unwrap();
            std::fs::write(&bad, &data[..data.len() / 2]).unwrap();
            assert!(inspect_native_audio_part(&bad).await.is_err());
            assert!(
                crate::evidence::inspect(std::fs::File::open(&source).unwrap(), ext, || true)
                    .is_err()
            );
        }
    }

    #[test]
    fn parses_valid_m4b_with_chapters_cover_and_tags() {
        let report = json!({
            "format": {
                "format_name": "mov,mp4,m4a,3gp,3g2,mj2",
                "duration": "6.050",
                "tags": {
                    "ALBUM": "Test Book",
                    "track": "2/5"
                }
            },
            "streams": [
                {
                    "codec_type": "audio",
                    "codec_name": "aac",
                    "sample_rate": "44100",
                    "channels": 1,
                    "duration": "6.000",
                    "tags": {
                        "language": "eng"
                    }
                },
                {
                    "codec_type": "data",
                    "codec_name": "bin_data"
                },
                {
                    "codec_type": "video",
                    "codec_name": "mjpeg",
                    "disposition": { "attached_pic": 1 }
                }
            ],
            "chapters": [
                { "start_time": "0.000", "end_time": "2.000" },
                { "start_time": "2.000", "end_time": "4.000" },
                { "start_time": "4.000", "end_time": "6.000" }
            ]
        });

        let parsed = parse_ffprobe_report(&report).unwrap();
        assert_eq!(parsed.track, Some(2));
        assert_eq!(parsed.total_tracks, Some(5));
        assert_eq!(parsed.album.as_deref(), Some("Test Book"));
        assert_eq!(parsed.language.as_deref(), Some("eng"));
        assert_eq!(parsed.chapter_bounds.len(), 3);
        assert_eq!(parsed.duration_sec, 6.0);

        let ms = verify_samples(&parsed, 6 * 44_100, 44_100).unwrap();
        assert_eq!(ms, 6000);
    }

    #[tokio::test]
    async fn native_audiobook_reads_chapters_alongside_timed_metadata() {
        let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/chapters.m4b");
        let proof = inspect_native_audio_part(&path).await.unwrap();
        assert_eq!(proof.chapters, 3);
        assert_eq!(proof.duration_ms, 1_500);
        assert_eq!(proof.album.as_deref(), Some("Test Volume"));
    }

    #[test]
    fn parses_valid_mp3_and_ignores_und_language() {
        let report = json!({
            "format": {
                "format_name": "mp3",
                "duration": "2.000",
                "tags": {
                    "track": "1",
                    "tracktotal": "3",
                    "album": "Parted Book",
                    "language": "und"
                }
            },
            "streams": [
                {
                    "codec_type": "audio",
                    "codec_name": "mp3",
                    "sample_rate": "44100",
                    "channels": 2,
                    "duration": "2.000"
                }
            ]
        });

        let parsed = parse_ffprobe_report(&report).unwrap();
        assert_eq!(parsed.track, Some(1));
        assert_eq!(parsed.total_tracks, Some(3));
        assert_eq!(parsed.album.as_deref(), Some("Parted Book"));
        assert_eq!(parsed.language, None);
        assert!(parsed.chapter_bounds.is_empty());
    }

    #[test]
    fn rejects_inflated_format_duration_and_misordered_chapters() {
        let inflated = json!({
            "format": {
                "format_name": "mov,mp4,m4a,3gp,3g2,mj2",
                "duration": "9.500"
            },
            "streams": [
                { "codec_type": "audio", "codec_name": "aac", "duration": "6.000" }
            ],
            "chapters": [
                { "start_time": "0.000", "end_time": "2.000" },
                { "start_time": "2.000", "end_time": "9.500" }
            ]
        });
        assert!(parse_ffprobe_report(&inflated).is_err());

        let overlapping = json!({
            "format": {
                "format_name": "mov,mp4,m4a,3gp,3g2,mj2",
                "duration": "6.000"
            },
            "streams": [
                { "codec_type": "audio", "codec_name": "aac", "duration": "6.000" }
            ],
            "chapters": [
                { "start_time": "0.000", "end_time": "2.500" },
                { "start_time": "2.000", "end_time": "4.000" }
            ]
        });
        assert!(parse_ffprobe_report(&overlapping).is_err());
    }

    #[test]
    fn rejects_bad_containers_codecs_and_multiple_streams() {
        let raw_aac = json!({
            "format": { "format_name": "aac", "duration": "2.0" },
            "streams": [{ "codec_type": "audio", "codec_name": "aac", "duration": "2.0" }]
        });
        assert!(parse_ffprobe_report(&raw_aac).is_err());

        let flac = json!({
            "format": { "format_name": "flac", "duration": "2.0" },
            "streams": [{ "codec_type": "audio", "codec_name": "flac", "duration": "2.0" }]
        });
        assert!(parse_ffprobe_report(&flac).is_err());

        let two_audio = json!({
            "format": { "format_name": "mp3", "duration": "2.0" },
            "streams": [
                { "codec_type": "audio", "codec_name": "mp3", "duration": "2.0" },
                { "codec_type": "audio", "codec_name": "mp3", "duration": "2.0" }
            ]
        });
        assert!(parse_ffprobe_report(&two_audio).is_err());

        let real_video = json!({
            "format": { "format_name": "mov,mp4,m4a,3gp,3g2,mj2", "duration": "2.0" },
            "streams": [
                { "codec_type": "audio", "codec_name": "aac", "duration": "2.0" },
                { "codec_type": "video", "codec_name": "h264" }
            ]
        });
        assert!(parse_ffprobe_report(&real_video).is_err());
    }

    #[test]
    fn rejects_invalid_track_total_and_truncation() {
        for tags in [
            json!({ "track": "5/3" }),
            json!({ "track": "0/3" }),
            json!({ "track": "2/0" }),
            json!({ "track": "2/4", "totaltracks": "5" }),
            json!({ "totaltracks": "5" }),
            json!({ "track": "+2" }),
            json!({ "track": "1/2/3" }),
        ] {
            let report = json!({
                "format": {
                    "format_name": "mp3",
                    "duration": "2.0",
                    "tags": tags
                },
                "streams": [{ "codec_type": "audio", "codec_name": "mp3", "duration": "2.0" }]
            });
            assert!(parse_ffprobe_report(&report).is_err());
        }

        let valid = json!({
            "format": { "format_name": "mp3", "duration": "2.0" },
            "streams": [{ "codec_type": "audio", "codec_name": "mp3", "duration": "2.0" }]
        });
        let parsed = parse_ffprobe_report(&valid).unwrap();
        assert!(verify_samples(&parsed, 0, 44100).is_err());
        assert!(verify_samples(&parsed, 3, 0).is_err());
        assert!(verify_samples(&parsed, 44100, 44100).is_err());
    }

    #[tokio::test]
    async fn rejects_relative_source_with_constant_error() {
        let err = inspect_audio_part(
            Path::new("ffprobe"),
            Path::new("ffmpeg"),
            Path::new("relative/book.m4b"),
        )
        .await
        .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(!err.to_string().contains("relative/book.m4b"));
    }

    #[tokio::test]
    async fn rejects_swapped_source_extension() {
        let dir = tempfile::tempdir().unwrap();
        for (format, wrong) in [("mp3", "M4B"), ("m4b", "MP3")] {
            let path = dir.path().join(format!("book.{wrong}"));
            let source = Path::new(env!("CARGO_MANIFEST_DIR"))
                .join(format!("tests/fixtures/silence.{format}"));
            std::fs::copy(source, &path).unwrap();
            let err = inspect_native_audio_part(&path).await.unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::InvalidData);
            assert!(err.to_string().contains("container format"));
        }
    }

    #[test]
    fn parses_explicit_narrator_and_ignores_artist_and_author() {
        let missing_narrator = json!({
            "format": {
                "format_name": "mp3",
                "duration": "2.0",
                "tags": {
                    "artist": "Some Artist",
                    "album_artist": "Some Album Artist",
                    "author": "Some Author",
                    "narrator": "   "
                }
            },
            "streams": [{ "codec_type": "audio", "codec_name": "mp3", "duration": "2.0" }]
        });
        assert_eq!(
            parse_ffprobe_report(&missing_narrator).unwrap().narrator,
            None
        );

        let mp3_trimmed = json!({
            "format": {
                "format_name": "mp3",
                "duration": "2.0",
                "tags": {
                    "artist": "Wrong Name",
                    "narrator": "  River Reed  "
                }
            },
            "streams": [{ "codec_type": "audio", "codec_name": "mp3", "duration": "2.0" }]
        });
        assert_eq!(
            parse_ffprobe_report(&mp3_trimmed)
                .unwrap()
                .narrator
                .as_deref(),
            Some("River Reed")
        );

        let mp3_txxx_and_stream = json!({
            "format": {
                "format_name": "mp3",
                "duration": "2.0",
                "tags": {
                    "TXXX:narrator": "River Reed"
                }
            },
            "streams": [{
                "codec_type": "audio",
                "codec_name": "mp3",
                "duration": "2.0",
                "tags": { "NARRATOR": "River Reed" }
            }]
        });
        assert_eq!(
            parse_ffprobe_report(&mp3_txxx_and_stream)
                .unwrap()
                .narrator
                .as_deref(),
            Some("River Reed")
        );

        let m4b_itunes = json!({
            "format": {
                "format_name": "mov,mp4,m4a,3gp,3g2,mj2",
                "duration": "2.0",
                "tags": {
                    "----:com.apple.iTunes:narrator": "River Reed"
                }
            },
            "streams": [{ "codec_type": "audio", "codec_name": "aac", "duration": "2.0" }]
        });
        assert_eq!(
            parse_ffprobe_report(&m4b_itunes)
                .unwrap()
                .narrator
                .as_deref(),
            Some("River Reed")
        );

        let m4b_nrt = json!({
            "format": {
                "format_name": "mov,mp4,m4a,3gp,3g2,mj2",
                "duration": "2.0",
                "tags": {
                    "©nrt": "River Reed"
                }
            },
            "streams": [{ "codec_type": "audio", "codec_name": "aac", "duration": "2.0" }]
        });
        assert_eq!(
            parse_ffprobe_report(&m4b_nrt).unwrap().narrator.as_deref(),
            Some("River Reed")
        );
    }

    #[test]
    fn rejects_conflicting_and_oversized_narrator_tags() {
        let format_vs_stream = json!({
            "format": {
                "format_name": "mp3",
                "duration": "2.0",
                "tags": { "narrator": "River Reed" }
            },
            "streams": [{
                "codec_type": "audio",
                "codec_name": "mp3",
                "duration": "2.0",
                "tags": { "narrator": "Other Reader" }
            }]
        });
        assert_eq!(
            parse_ffprobe_report(&format_vs_stream).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );

        let variant_conflict_same_map = json!({
            "format": {
                "format_name": "mp3",
                "duration": "2.0",
                "tags": {
                    "narrator": "River Reed",
                    "TXXX:narrator": "Other Reader"
                }
            },
            "streams": [{ "codec_type": "audio", "codec_name": "mp3", "duration": "2.0" }]
        });
        assert_eq!(
            parse_ffprobe_report(&variant_conflict_same_map)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );

        let variant_conflict_cross_map = json!({
            "format": {
                "format_name": "mov,mp4,m4a,3gp,3g2,mj2",
                "duration": "2.0",
                "tags": { "narrator": "River Reed" }
            },
            "streams": [{
                "codec_type": "audio",
                "codec_name": "aac",
                "duration": "2.0",
                "tags": { "----:com.apple.iTunes:narrator": "Other Reader" }
            }]
        });
        assert_eq!(
            parse_ffprobe_report(&variant_conflict_cross_map)
                .unwrap_err()
                .kind(),
            io::ErrorKind::InvalidData
        );

        let oversized = json!({
            "format": {
                "format_name": "mp3",
                "duration": "2.0",
                "tags": { "narrator": "a".repeat(MAX_NARRATOR_LEN + 1) }
            },
            "streams": [{ "codec_type": "audio", "codec_name": "mp3", "duration": "2.0" }]
        });
        assert_eq!(
            parse_ffprobe_report(&oversized).unwrap_err().kind(),
            io::ErrorKind::InvalidData
        );
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn native_audio_preserves_error_kinds_and_ignores_helper() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let missing = dir.path().join("does-not-exist.mp3");
        let err = inspect_audio_part(Path::new("ffprobe"), Path::new("ffmpeg"), &missing)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::NotFound);

        let media = dir.path().join("book.mp3");
        std::fs::write(&media, b"fake").unwrap();
        let bad_ffprobe = dir.path().join("bad_ffprobe");
        std::fs::write(
            &bad_ffprobe,
            format!(
                "#!/bin/sh\necho 'demux error on {}' >&2\nexit 7\n",
                media.display()
            ),
        )
        .unwrap();
        std::fs::set_permissions(&bad_ffprobe, std::fs::Permissions::from_mode(0o700)).unwrap();
        let err = inspect_audio_part(&bad_ffprobe, Path::new("ffmpeg"), &media)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
        let msg = err.to_string();
        assert!(msg.contains("unsupported or incomplete audio metadata"));
        assert!(
            !msg.contains(&*media.to_string_lossy()),
            "raw path leaked: {msg}"
        );
    }
}
