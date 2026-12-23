//! Bounded MP3 and AAC M4B audio-part verification via FFprobe and full FFmpeg decode.
use serde_json::{Map, Value};
use std::io;
use std::path::Path;
use std::process::Stdio;
use std::time::Duration;
use tokio::io::{AsyncRead, AsyncReadExt};

const FFPROBE_TIMEOUT: Duration = Duration::from_secs(15);
const FFMPEG_MIN_TIMEOUT_SECS: u64 = 30;
const FFMPEG_MAX_TIMEOUT_SECS: u64 = 300;
const MAX_FFPROBE_STDOUT: u64 = 1024 * 1024;
const MAX_STDERR: u64 = 64 * 1024;
const MAX_CHAPTERS: usize = 10_000;
const MAX_DURATION_SECS: f64 = 30.0 * 24.0 * 3600.0;
const CODEC_TOLERANCE_SEC: f64 = 0.15;
const CHAPTER_GAP_TOLERANCE_SEC: f64 = 0.005;
const DECODE_BYTES_PER_SEC: u64 = 8_000 * 2;
const DECODE_CHUNK_BYTES: usize = 16 * 1024;
const MAX_NARRATOR_LEN: usize = 256;
const NARRATOR_TAG_KEYS: &[&str] = &[
    "narrator",
    "txxx:narrator",
    "----:com.apple.itunes:narrator",
    "©nrt",
];

/// Verified metadata and decoded duration for an MP3 or AAC M4B audio part.
#[derive(Debug, Clone, PartialEq, Eq)]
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

async fn bounded_read(input: impl AsyncRead + Unpin, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    input.take(limit + 1).read_to_end(&mut bytes).await?;
    if bytes.len() as u64 > limit {
        return Err(invalid_data("subprocess output exceeded limit"));
    }
    Ok(bytes)
}

async fn count_pcm_stream(mut input: impl AsyncRead + Unpin, max_bytes: u64) -> io::Result<u64> {
    let mut buf = vec![0u8; DECODE_CHUNK_BYTES];
    let mut total = 0u64;
    loop {
        let n = input.read(&mut buf).await?;
        if n == 0 {
            return Ok(total);
        }
        total = total.saturating_add(n as u64);
        if total > max_bytes {
            return Err(invalid_data("decoded audio exceeded expected duration"));
        }
    }
}

fn sanitize_stderr_snippet(raw: &[u8], source: &Path) -> String {
    let text = String::from_utf8_lossy(raw);
    let src_str = source.to_string_lossy();
    let scrubbed = if !src_str.is_empty() {
        text.replace(src_str.as_ref(), "<source>")
    } else {
        text.into_owned()
    };
    let mut out = String::new();
    for ch in scrubbed.chars() {
        if out.len() >= 240 {
            break;
        }
        if ch.is_control() {
            if !out.ends_with(' ') {
                out.push(' ');
            }
        } else {
            out.push(ch);
        }
    }
    out.trim().to_owned()
}

fn process_exit_error(
    tool: &str,
    status: std::process::ExitStatus,
    stderr_bytes: &[u8],
    source: &Path,
) -> io::Error {
    let code = status
        .code()
        .map(|c| c.to_string())
        .unwrap_or_else(|| "signal".to_owned());
    let detail = sanitize_stderr_snippet(stderr_bytes, source);
    if detail.is_empty() {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{tool} exited with status {code}"),
        )
    } else {
        io::Error::new(
            io::ErrorKind::InvalidData,
            format!("{tool} exited with status {code}: {detail}"),
        )
    }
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

fn verify_source_extension(source: &Path, container: ContainerKind) -> io::Result<()> {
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
    if container != expected {
        return Err(invalid_data(
            "container format does not match source extension",
        ));
    }
    Ok(())
}

fn verify_decoded_bytes(probe: &ParsedProbe, decoded_bytes: u64) -> io::Result<u64> {
    if decoded_bytes == 0 || !decoded_bytes.is_multiple_of(2) {
        return Err(invalid_data("decoded audio stream is empty or misaligned"));
    }
    let decoded_duration_sec = (decoded_bytes as f64) / (DECODE_BYTES_PER_SEC as f64);
    if (decoded_duration_sec - probe.duration_sec).abs() > CODEC_TOLERANCE_SEC {
        return Err(invalid_data("decoded duration mismatches probed duration"));
    }
    let playable_duration = probe.duration_sec.min(decoded_duration_sec);
    for &(_, end) in &probe.chapter_bounds {
        if end > playable_duration + CODEC_TOLERANCE_SEC {
            return Err(invalid_data("chapter ends after decoded audio"));
        }
    }
    let duration_ms = (decoded_duration_sec * 1000.0).round() as u64;
    if duration_ms == 0 {
        return Err(invalid_data("decoded audio duration is zero"));
    }
    Ok(duration_ms)
}

async fn run_ffprobe(ffprobe_bin: &Path, source: &Path) -> io::Result<Value> {
    let mut cmd = crate::sanitized_command(ffprobe_bin);
    cmd.args([
        "-v",
        "error",
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        "mp3,mov",
        "-of",
        "json",
        "-show_streams",
        "-show_format",
        "-show_chapters",
    ])
    .arg(source)
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .map_err(|e| io::Error::new(e.kind(), format!("failed to launch ffprobe: {}", e.kind())))?;
    let stdout = match child.stdout.take() {
        Some(s) => s,
        None => {
            crate::kill_and_reap(&mut child).await;
            return Err(invalid_data("missing ffprobe stdout"));
        }
    };
    let stderr = match child.stderr.take() {
        Some(s) => s,
        None => {
            crate::kill_and_reap(&mut child).await;
            return Err(invalid_data("missing ffprobe stderr"));
        }
    };

    let result = tokio::time::timeout(FFPROBE_TIMEOUT, async {
        let (stdout_bytes, stderr_bytes) = tokio::try_join!(
            bounded_read(stdout, MAX_FFPROBE_STDOUT),
            bounded_read(stderr, MAX_STDERR),
        )?;
        let status = child
            .wait()
            .await
            .map_err(|e| io::Error::new(e.kind(), format!("ffprobe wait failed: {}", e.kind())))?;
        Ok::<_, io::Error>((stdout_bytes, stderr_bytes, status))
    })
    .await;
    let (stdout_bytes, stderr_bytes, status) = match result {
        Ok(Ok(triple)) => triple,
        Ok(Err(err)) => {
            crate::kill_and_reap(&mut child).await;
            return Err(err);
        }
        Err(_) => {
            crate::kill_and_reap(&mut child).await;
            return Err(io::Error::new(io::ErrorKind::TimedOut, "ffprobe timed out"));
        }
    };

    if !status.success() {
        return Err(process_exit_error("ffprobe", status, &stderr_bytes, source));
    }
    serde_json::from_slice::<Value>(&stdout_bytes)
        .map_err(|_| invalid_data("ffprobe returned invalid json"))
}

async fn run_ffmpeg_decode(
    ffmpeg_bin: &Path,
    source: &Path,
    probe: &ParsedProbe,
) -> io::Result<u64> {
    let timeout_secs = ((probe.duration_sec / 10.0).ceil() as u64)
        .clamp(FFMPEG_MIN_TIMEOUT_SECS, FFMPEG_MAX_TIMEOUT_SECS);
    let max_bytes =
        ((probe.duration_sec + CODEC_TOLERANCE_SEC) * DECODE_BYTES_PER_SEC as f64).ceil() as u64;
    let max_bytes = max_bytes.saturating_add(2);

    let mut cmd = crate::sanitized_command(ffmpeg_bin);
    cmd.args([
        "-nostdin",
        "-v",
        "error",
        "-xerror",
        "-protocol_whitelist",
        "file",
        "-format_whitelist",
        "mp3,mov",
        "-i",
    ])
    .arg(source)
    .args([
        "-map", "0:a:0", "-ac", "1", "-ar", "8000", "-f", "s16le", "pipe:1",
    ])
    .stdin(Stdio::null())
    .stdout(Stdio::piped())
    .stderr(Stdio::piped())
    .kill_on_drop(true);

    let mut child = cmd
        .spawn()
        .map_err(|e| io::Error::new(e.kind(), format!("failed to launch ffmpeg: {}", e.kind())))?;
    let stdout = match child.stdout.take() {
        Some(s) => s,
        None => {
            crate::kill_and_reap(&mut child).await;
            return Err(invalid_data("missing ffmpeg stdout"));
        }
    };
    let stderr = match child.stderr.take() {
        Some(s) => s,
        None => {
            crate::kill_and_reap(&mut child).await;
            return Err(invalid_data("missing ffmpeg stderr"));
        }
    };

    let result = tokio::time::timeout(Duration::from_secs(timeout_secs), async {
        let (decoded_bytes, stderr_bytes) = tokio::try_join!(
            count_pcm_stream(stdout, max_bytes),
            bounded_read(stderr, MAX_STDERR),
        )?;
        let status = child
            .wait()
            .await
            .map_err(|e| io::Error::new(e.kind(), format!("ffmpeg wait failed: {}", e.kind())))?;
        Ok::<_, io::Error>((decoded_bytes, stderr_bytes, status))
    })
    .await;
    let (decoded_bytes, stderr_bytes, status) = match result {
        Ok(Ok(triple)) => triple,
        Ok(Err(err)) => {
            crate::kill_and_reap(&mut child).await;
            return Err(err);
        }
        Err(_) => {
            crate::kill_and_reap(&mut child).await;
            return Err(io::Error::new(
                io::ErrorKind::TimedOut,
                "ffmpeg decode timed out",
            ));
        }
    };

    if !status.success() {
        return Err(process_exit_error(
            "ffmpeg decode",
            status,
            &stderr_bytes,
            source,
        ));
    }
    Ok(decoded_bytes)
}

fn file_identity_snapshot(
    meta: &std::fs::Metadata,
) -> (u64, u64, u64, Option<std::time::SystemTime>) {
    #[cfg(unix)]
    let (dev, ino) = {
        use std::os::unix::fs::MetadataExt;
        (meta.dev(), meta.ino())
    };
    #[cfg(not(unix))]
    let (dev, ino) = (0u64, 0u64);
    (dev, ino, meta.len(), meta.modified().ok())
}

/// Validate an MP3 or AAC M4B audio part via FFprobe metadata and full FFmpeg decode.
pub async fn inspect_audio_part(
    ffprobe_bin: &Path,
    ffmpeg_bin: &Path,
    source: &Path,
) -> io::Result<AudioPartProof> {
    if !source.is_absolute() {
        return Err(invalid_input("audio part source must be an absolute path"));
    }
    let meta_before = tokio::fs::symlink_metadata(source).await.map_err(|e| {
        io::Error::new(
            e.kind(),
            format!("audio part source is not accessible: {}", e.kind()),
        )
    })?;
    if meta_before.file_type().is_symlink() || !meta_before.is_file() {
        return Err(invalid_input("audio part source must be a regular file"));
    }
    let before_id = file_identity_snapshot(&meta_before);

    let report = run_ffprobe(ffprobe_bin, source).await?;
    let probe = parse_ffprobe_report(&report)?;
    verify_source_extension(source, probe.container)?;
    let decoded_bytes = run_ffmpeg_decode(ffmpeg_bin, source, &probe).await?;
    let duration_ms = verify_decoded_bytes(&probe, decoded_bytes)?;

    let meta_after = tokio::fs::symlink_metadata(source)
        .await
        .map_err(|_| invalid_data("audio part source disappeared during inspection"))?;
    if meta_after.file_type().is_symlink()
        || !meta_after.is_file()
        || file_identity_snapshot(&meta_after) != before_id
    {
        return Err(invalid_data("audio part source changed during inspection"));
    }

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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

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

        let ms = verify_decoded_bytes(&parsed, 6 * DECODE_BYTES_PER_SEC).unwrap();
        assert_eq!(ms, 6000);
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
        assert!(verify_decoded_bytes(&parsed, 0).is_err());
        assert!(verify_decoded_bytes(&parsed, 3).is_err());
        assert!(verify_decoded_bytes(&parsed, DECODE_BYTES_PER_SEC).is_err());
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

    #[test]
    fn rejects_swapped_source_extension() {
        let mp3_report = json!({
            "format": { "format_name": "mp3", "duration": "2.0" },
            "streams": [{ "codec_type": "audio", "codec_name": "mp3", "duration": "2.0" }]
        });
        let mp3_probe = parse_ffprobe_report(&mp3_report).unwrap();
        assert!(verify_source_extension(Path::new("/tmp/book.mp3"), mp3_probe.container).is_ok());
        assert!(verify_source_extension(Path::new("/tmp/book.MP3"), mp3_probe.container).is_ok());
        let err =
            verify_source_extension(Path::new("/tmp/book.m4b"), mp3_probe.container).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);

        let m4b_report = json!({
            "format": { "format_name": "mov,mp4,m4a,3gp,3g2,mj2", "duration": "2.0" },
            "streams": [{ "codec_type": "audio", "codec_name": "aac", "duration": "2.0" }]
        });
        let m4b_probe = parse_ffprobe_report(&m4b_report).unwrap();
        assert!(verify_source_extension(Path::new("/tmp/book.M4B"), m4b_probe.container).is_ok());
        let err =
            verify_source_extension(Path::new("/tmp/book.mp3"), m4b_probe.container).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidData);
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
    async fn mp_p2_05_preserves_error_kinds_and_sanitized_exit_diagnostics() {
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
        assert!(msg.contains("status 7"), "missing exit code: {msg}");
        assert!(msg.contains("demux error"), "missing stderr snippet: {msg}");
        assert!(
            !msg.contains(&*media.to_string_lossy()),
            "raw path leaked: {msg}"
        );
    }
}
