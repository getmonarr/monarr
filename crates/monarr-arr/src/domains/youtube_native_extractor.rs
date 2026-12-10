#![forbid(unsafe_code)]

//! Pure-Rust YouTube InnerTube extractor, DASH stream selector, chunked Range downloader,
//! and channel/playlist backfill client replacing external `yt-dlp` for YouTube sources.

use crate::domains::feeds::YouTubeAtomEntry;
use chrono::{DateTime, Duration as ChronoDuration, NaiveDate, Utc};
use monarr_core::{MonarrError, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

const INNERTUBE_PLAYER_URL: &str = "https://www.youtube.com/youtubei/v1/player?prettyPrint=false";
const INNERTUBE_BROWSE_URL: &str = "https://www.youtube.com/youtubei/v1/browse?prettyPrint=false";
const INNERTUBE_SEARCH_URL: &str = "https://www.youtube.com/youtubei/v1/search?prettyPrint=false";
const INNERTUBE_RESOLVE_URL: &str =
    "https://www.youtube.com/youtubei/v1/navigation/resolve_url?prettyPrint=false";
const MAX_INNERTUBE_SEARCH_BYTES: usize = 4 * 1024 * 1024;

const UA_ANDROID_VR: &str =
    "com.google.android.apps.youtube.vr.oculus/1.60.19 (Linux; U; Android 12L; eureka-user Build/SQ3A.220605.009.A1) gzip";
const UA_IOS: &str =
    "com.google.ios.youtube/19.45.4 (iPhone16,2; U; CPU iOS 18_1_0 like Mac OS X;)";
const UA_WEB: &str =
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

const CHUNK_SIZE_BYTES: u64 = 8 * 1024 * 1024;
const MAX_CHUNK_RETRIES: u32 = 5;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativeStreamFormat {
    pub itag: u32,
    pub url: String,
    pub mime_type: String,
    pub codecs: String,
    pub is_video: bool,
    pub is_audio: bool,
    pub is_progressive: bool,
    pub width: Option<u32>,
    pub height: Option<u32>,
    pub fps: Option<u32>,
    pub bitrate: u64,
    pub content_length: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct NativePlayerMetadata {
    pub video_id: String,
    pub title: String,
    pub description: Option<String>,
    pub duration_secs: Option<i64>,
    pub upload_date: Option<DateTime<Utc>>,
    pub channel_id: Option<String>,
    pub author: Option<String>,
    pub is_live: bool,
    pub thumbnail_url: Option<String>,
    pub user_agent: String,
    pub progressive_formats: Vec<NativeStreamFormat>,
    pub adaptive_formats: Vec<NativeStreamFormat>,
}

#[derive(Debug, Clone)]
pub enum SelectedStreams {
    /// Separate DASH video + audio streams to remux into MP4.
    SeparateAv {
        video: NativeStreamFormat,
        audio: NativeStreamFormat,
        user_agent: String,
    },
    /// Single progressive video+audio MP4 stream.
    Progressive {
        stream: NativeStreamFormat,
        user_agent: String,
    },
    /// Audio-only stream.
    AudioOnly {
        audio: NativeStreamFormat,
        user_agent: String,
    },
}

/// Extract an 11-character YouTube video ID from common YouTube URL forms.
pub fn extract_video_id(url_or_id: &str) -> Option<String> {
    let s = url_or_id.trim();
    if is_valid_video_id(s) {
        return Some(s.to_string());
    }
    if let Ok(u) = reqwest::Url::parse(s) {
        let host = u.host_str().unwrap_or("").to_ascii_lowercase();
        if host == "youtu.be" || host == "www.youtu.be" {
            if let Some(seg) = u.path_segments().and_then(|mut p| p.next()) {
                if is_valid_video_id(seg) {
                    return Some(seg.to_string());
                }
            }
        }
        if host == "youtube.com" || host.ends_with(".youtube.com") || host == "youtube-nocookie.com"
        {
            for (k, v) in u.query_pairs() {
                if k == "v" && is_valid_video_id(&v) {
                    return Some(v.into_owned());
                }
            }
            if let Some(segs) = u.path_segments() {
                let parts: Vec<&str> = segs.collect();
                for prefix in ["shorts", "embed", "live", "v"] {
                    if parts.len() >= 2 && parts[0] == prefix && is_valid_video_id(parts[1]) {
                        return Some(parts[1].to_string());
                    }
                }
            }
        }
    }
    None
}

pub fn is_youtube_url(raw: &str) -> bool {
    if let Ok(u) = reqwest::Url::parse(raw.trim()) {
        if let Some(host) = u.host_str() {
            let h = host.to_ascii_lowercase();
            return h == "youtube.com"
                || h.ends_with(".youtube.com")
                || h == "youtu.be"
                || h == "www.youtu.be"
                || h == "youtube-nocookie.com";
        }
    }
    false
}

fn is_valid_video_id(s: &str) -> bool {
    s.len() == 11
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
}

struct ClientProfile {
    name: &'static str,
    user_agent: &'static str,
    context: Value,
}

fn innertube_player_profiles() -> Vec<ClientProfile> {
    vec![
        ClientProfile {
            name: "ANDROID_VR",
            user_agent: UA_ANDROID_VR,
            context: json!({
                "client": {
                    "clientName": "ANDROID_VR",
                    "clientVersion": "1.60.19",
                    "deviceMake": "Oculus",
                    "deviceModel": "Quest 3",
                    "androidSdkVersion": 32,
                    "osName": "Android",
                    "osVersion": "12L",
                    "hl": "en",
                    "gl": "US"
                }
            }),
        },
        ClientProfile {
            name: "IOS",
            user_agent: UA_IOS,
            context: json!({
                "client": {
                    "clientName": "IOS",
                    "clientVersion": "19.45.4",
                    "deviceMake": "Apple",
                    "deviceModel": "iPhone16,2",
                    "osName": "iPhone",
                    "osVersion": "18.1.0.22B83",
                    "hl": "en",
                    "gl": "US"
                }
            }),
        },
    ]
}

fn parse_codecs(mime_type: &str) -> String {
    if let Some(idx) = mime_type.find("codecs=\"") {
        let rest = &mime_type[idx + 8..];
        if let Some(end) = rest.find('"') {
            return rest[..end].to_string();
        }
    }
    String::new()
}

fn parse_format(v: &Value, is_progressive: bool) -> Option<NativeStreamFormat> {
    let url = v.get("url").and_then(Value::as_str)?.trim().to_string();
    if url.is_empty() {
        return None;
    }
    let itag = v.get("itag").and_then(Value::as_u64)? as u32;
    let mime_type = v
        .get("mimeType")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_string();
    let codecs = parse_codecs(&mime_type);
    let lower_mime = mime_type.to_ascii_lowercase();
    let is_video = lower_mime.starts_with("video/");
    let is_audio =
        lower_mime.starts_with("audio/") || (is_progressive && lower_mime.contains("mp4a"));
    let width = v.get("width").and_then(Value::as_u64).map(|x| x as u32);
    let height = v.get("height").and_then(Value::as_u64).map(|x| x as u32);
    let fps = v.get("fps").and_then(Value::as_u64).map(|x| x as u32);
    let bitrate = v.get("bitrate").and_then(Value::as_u64).unwrap_or(0);
    let content_length = v
        .get("contentLength")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<u64>().ok())
        .or_else(|| v.get("contentLength").and_then(Value::as_u64));

    Some(NativeStreamFormat {
        itag,
        url,
        mime_type,
        codecs,
        is_video,
        is_audio,
        is_progressive,
        width,
        height,
        fps,
        bitrate,
        content_length,
    })
}

fn parse_upload_date_str(raw: &str) -> Option<DateTime<Utc>> {
    let t = raw.trim();
    if let Ok(dt) = DateTime::parse_from_rfc3339(t) {
        return Some(dt.with_timezone(&Utc));
    }
    if let Ok(nd) = NaiveDate::parse_from_str(t, "%Y-%m-%d") {
        return nd.and_hms_opt(0, 0, 0).map(|ndt| ndt.and_utc());
    }
    None
}

/// Parse an InnerTube `/youtubei/v1/player` JSON payload into `NativePlayerMetadata`.
pub fn parse_innertube_player_response(
    video_id: &str,
    user_agent: &str,
    val: &Value,
) -> Result<NativePlayerMetadata> {
    let ps = val.get("playabilityStatus").unwrap_or(&Value::Null);
    let status = ps
        .get("status")
        .and_then(Value::as_str)
        .unwrap_or("UNKNOWN");
    if status != "OK" {
        let reason = ps
            .get("reason")
            .and_then(Value::as_str)
            .unwrap_or("unplayable video");
        return Err(MonarrError::Network(format!(
            "youtube_innertube: video {video_id} returned {status}: {reason}"
        )));
    }

    let vd = val.get("videoDetails").unwrap_or(&Value::Null);
    let mf = val
        .get("microformat")
        .and_then(|m| m.get("playerMicroformatRenderer"))
        .unwrap_or(&Value::Null);

    let title = vd
        .get("title")
        .and_then(Value::as_str)
        .unwrap_or(video_id)
        .to_string();
    let description = vd
        .get("shortDescription")
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|s| !s.is_empty());
    let duration_secs = vd
        .get("lengthSeconds")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<i64>().ok())
        .or_else(|| vd.get("lengthSeconds").and_then(Value::as_i64));
    let channel_id = vd
        .get("channelId")
        .and_then(Value::as_str)
        .map(str::to_string);
    let author = vd.get("author").and_then(Value::as_str).map(str::to_string);
    let is_live = vd
        .get("isLiveContent")
        .and_then(Value::as_bool)
        .unwrap_or(false)
        && vd.get("isLive").and_then(Value::as_bool).unwrap_or(false);
    let upload_date = mf
        .get("publishDate")
        .or_else(|| mf.get("uploadDate"))
        .and_then(Value::as_str)
        .and_then(parse_upload_date_str);
    let thumbnail_url = vd
        .get("thumbnail")
        .and_then(|t| t.get("thumbnails"))
        .and_then(Value::as_array)
        .and_then(|arr| arr.last())
        .and_then(|t| t.get("url"))
        .and_then(Value::as_str)
        .map(str::to_string);

    let sd = val.get("streamingData").unwrap_or(&Value::Null);
    let progressive_formats = sd
        .get("formats")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|f| parse_format(f, true))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();
    let adaptive_formats = sd
        .get("adaptiveFormats")
        .and_then(Value::as_array)
        .map(|arr| {
            arr.iter()
                .filter_map(|f| parse_format(f, false))
                .collect::<Vec<_>>()
        })
        .unwrap_or_default();

    if progressive_formats.is_empty() && adaptive_formats.is_empty() {
        return Err(MonarrError::Network(format!(
            "youtube_innertube: video {video_id} exposed no direct stream URLs"
        )));
    }

    Ok(NativePlayerMetadata {
        video_id: video_id.to_string(),
        title,
        description,
        duration_secs,
        upload_date,
        channel_id,
        author,
        is_live,
        thumbnail_url,
        user_agent: user_agent.to_string(),
        progressive_formats,
        adaptive_formats,
    })
}

/// Fetch playable stream metadata via YouTube InnerTube (`ANDROID_VR` with `IOS` fallback).
pub async fn fetch_player_info(
    http: &reqwest::Client,
    url_or_id: &str,
) -> Result<NativePlayerMetadata> {
    let video_id = extract_video_id(url_or_id).ok_or_else(|| {
        MonarrError::Parse(format!(
            "could not extract YouTube video ID from '{url_or_id}'"
        ))
    })?;

    let mut errors = Vec::new();
    for profile in innertube_player_profiles() {
        let body = json!({
            "videoId": video_id,
            "context": profile.context,
            "contentCheckOk": true,
            "racyCheckOk": true,
        });
        let resp = match http
            .post(INNERTUBE_PLAYER_URL)
            .header(reqwest::header::USER_AGENT, profile.user_agent)
            .json(&body)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                errors.push(format!("{}: {e}", profile.name));
                continue;
            }
        };
        if !resp.status().is_success() {
            errors.push(format!("{}: HTTP {}", profile.name, resp.status()));
            continue;
        }
        let val: Value = match resp.json().await {
            Ok(v) => v,
            Err(e) => {
                errors.push(format!("{}: invalid JSON: {e}", profile.name));
                continue;
            }
        };
        match parse_innertube_player_response(&video_id, profile.user_agent, &val) {
            Ok(meta) => return Ok(meta),
            Err(e) => errors.push(format!("{}: {e}", profile.name)),
        }
    }

    Err(MonarrError::Network(format!(
        "youtube_innertube: all player clients failed for {video_id}: {}",
        errors.join("; ")
    )))
}

fn parse_max_height(quality: &str) -> Option<u32> {
    let q = quality.trim().to_ascii_lowercase();
    if q == "audio" || q == "audio_only" {
        return None;
    }
    if q.contains("2160") || q == "4k" {
        return Some(2160);
    }
    if q.contains("1440") {
        return Some(1440);
    }
    if q.contains("1080") {
        return Some(1080);
    }
    if q.contains("720") {
        return Some(720);
    }
    if q.contains("480") {
        return Some(480);
    }
    if q.contains("360") {
        return Some(360);
    }
    Some(1080)
}

fn codec_matches(codecs: &str, wanted: &str) -> bool {
    let c = codecs.to_ascii_lowercase();
    match wanted.trim().to_ascii_lowercase().as_str() {
        "" | "any" => true,
        "avc1" | "h264" => c.contains("avc1"),
        "vp9" | "vp09" => c.contains("vp9") || c.contains("vp09"),
        "av1" | "av01" => c.contains("av01"),
        "hevc" | "hev1" | "h265" => c.contains("hev1") || c.contains("hvc1"),
        other => c.contains(other),
    }
}

/// Select the best MP4/AAC adaptive pair (or progressive/audio fallback) matching preset constraints.
pub fn select_best_streams(
    meta: &NativePlayerMetadata,
    quality: &str,
    video_codec: &str,
    _audio_format: &str,
) -> Result<SelectedStreams> {
    let ua = meta.user_agent.clone();
    let best_audio = meta
        .adaptive_formats
        .iter()
        .filter(|f| f.is_audio && f.mime_type.to_ascii_lowercase().starts_with("audio/mp4"))
        .max_by_key(|f| (f.codecs.contains("mp4a") as u8, f.bitrate))
        .cloned();

    if quality.trim().eq_ignore_ascii_case("audio")
        || quality.trim().eq_ignore_ascii_case("audio_only")
    {
        if let Some(audio) = best_audio {
            return Ok(SelectedStreams::AudioOnly {
                audio,
                user_agent: ua,
            });
        }
        return Err(MonarrError::Parse(
            "no audio/mp4 adaptive stream available for audio-only selection".into(),
        ));
    }

    let max_h = parse_max_height(quality).unwrap_or(1080);
    let wanted_codec = if video_codec.trim().is_empty() || video_codec.eq_ignore_ascii_case("any") {
        // Prefer H.264/avc1 in pure-Rust MP4 remuxer unless user explicitly picks another codec
        "avc1"
    } else {
        video_codec.trim()
    };

    let pick_video = |strict_codec: bool| -> Option<NativeStreamFormat> {
        let mp4_videos: Vec<&NativeStreamFormat> = meta
            .adaptive_formats
            .iter()
            .filter(|f| {
                f.is_video
                    && f.mime_type.to_ascii_lowercase().starts_with("video/mp4")
                    && (!strict_codec || codec_matches(&f.codecs, wanted_codec))
            })
            .collect();
        mp4_videos
            .iter()
            .filter(|f| f.height.unwrap_or(0) <= max_h)
            .max_by_key(|f| (f.height.unwrap_or(0), f.fps.unwrap_or(0), f.bitrate))
            .copied()
            .or_else(|| {
                mp4_videos
                    .iter()
                    .min_by_key(|f| (f.height.unwrap_or(u32::MAX), std::cmp::Reverse(f.bitrate)))
                    .copied()
            })
            .cloned()
    };

    let best_video = pick_video(true).or_else(|| pick_video(false));
    if let (Some(video), Some(audio)) = (best_video, best_audio) {
        return Ok(SelectedStreams::SeparateAv {
            video,
            audio,
            user_agent: ua,
        });
    }

    if let Some(prog) = meta
        .progressive_formats
        .iter()
        .filter(|f| f.mime_type.to_ascii_lowercase().starts_with("video/mp4"))
        .filter(|f| f.height.unwrap_or(0) <= max_h)
        .max_by_key(|f| (f.height.unwrap_or(0), f.bitrate))
        .or_else(|| meta.progressive_formats.first())
        .cloned()
    {
        return Ok(SelectedStreams::Progressive {
            stream: prog,
            user_agent: ua,
        });
    }

    Err(MonarrError::Parse(format!(
        "no compatible MP4 video/audio streams found for {}",
        meta.video_id
    )))
}

/// Per-download HTTP context shared by every stream fetched for one job.
#[derive(Clone, Copy)]
pub struct StreamDownloadCtx<'a> {
    pub http: &'a reqwest::Client,
    pub user_agent: &'a str,
    pub timeout_secs: u64,
    pub cancel: &'a CancellationToken,
}

/// Download a DASH/progressive media URL in bounded 8 MiB HTTP Range chunks with retries.
pub async fn download_stream_chunked<F>(
    ctx: StreamDownloadCtx<'_>,
    url: &str,
    content_length: Option<u64>,
    dest: &Path,
    mut on_progress: F,
) -> Result<u64>
where
    F: FnMut(u64, Option<u64>),
{
    let StreamDownloadCtx {
        http,
        user_agent,
        timeout_secs,
        cancel,
    } = ctx;
    let mut file = tokio::fs::File::create(dest).await.map_err(|e| {
        MonarrError::Storage(format!(
            "failed creating stream temp file '{}': {e}",
            dest.display()
        ))
    })?;
    let mut downloaded = 0u64;
    let chunk_timeout = Duration::from_secs(timeout_secs.clamp(30, 300));

    let res: Result<u64> = async {
        let Some(total) = content_length.filter(|&n| n > 0) else {
            // Single streamed GET when server omits contentLength
            let mut resp = http
                .get(url)
                .header(reqwest::header::USER_AGENT, user_agent)
                .timeout(Duration::from_secs(timeout_secs.max(60)))
                .send()
                .await
                .map_err(|e| MonarrError::Network(format!("stream GET failed: {e}")))?;
            if !resp.status().is_success() {
                return Err(MonarrError::Network(format!(
                    "stream GET returned HTTP {}",
                    resp.status()
                )));
            }
            let total_hdr = resp.content_length();
            while let Some(bytes) = tokio::select! {
                _ = cancel.cancelled() => return Err(MonarrError::Policy("download cancelled".into())),
                chunk = resp.chunk() => chunk.map_err(|e| MonarrError::Network(format!("stream chunk error: {e}")))?,
            } {
                file.write_all(&bytes).await.map_err(|e| {
                    MonarrError::Storage(format!("stream write failed: {e}"))
                })?;
                downloaded += bytes.len() as u64;
                on_progress(downloaded, total_hdr);
            }
            file.flush()
                .await
                .map_err(|e| MonarrError::Storage(format!("stream flush failed: {e}")))?;
            return Ok(downloaded);
        };

        while downloaded < total {
            let end = (downloaded + CHUNK_SIZE_BYTES - 1).min(total - 1);
            let range_hdr = format!("bytes={downloaded}-{end}");
            let mut attempt = 0u32;
            loop {
                if cancel.is_cancelled() {
                    return Err(MonarrError::Policy("download cancelled".into()));
                }
                let attempt_res = async {
                    let mut resp = http
                        .get(url)
                        .header(reqwest::header::USER_AGENT, user_agent)
                        .header(reqwest::header::RANGE, &range_hdr)
                        .timeout(chunk_timeout)
                        .send()
                        .await
                        .map_err(|e| MonarrError::Network(format!("range request failed: {e}")))?;
                    let st = resp.status();
                    if !(st.is_success() || st == reqwest::StatusCode::PARTIAL_CONTENT) {
                        return Err(MonarrError::Network(format!(
                            "range request returned HTTP {st}"
                        )));
                    }
                    let mut chunk_bytes = Vec::new();
                    while let Some(b) = tokio::select! {
                        _ = cancel.cancelled() => return Err(MonarrError::Policy("download cancelled".into())),
                        part = resp.chunk() => part.map_err(|e| MonarrError::Network(format!("range chunk read failed: {e}")))?,
                    } {
                        chunk_bytes.extend_from_slice(&b);
                    }
                    Ok(chunk_bytes)
                }
                .await;

                match attempt_res {
                    Ok(chunk_bytes) => {
                        if chunk_bytes.is_empty() {
                            return Err(MonarrError::Network("unexpected empty range chunk".into()));
                        }
                        file.write_all(&chunk_bytes).await.map_err(|e| {
                            MonarrError::Storage(format!("range write failed: {e}"))
                        })?;
                        downloaded += chunk_bytes.len() as u64;
                        on_progress(downloaded, Some(total));
                        break;
                    }
                    Err(e) if attempt < MAX_CHUNK_RETRIES => {
                        attempt += 1;
                        let backoff_ms = 500u64 << (attempt - 1);
                        tokio::select! {
                            _ = cancel.cancelled() => return Err(MonarrError::Policy("download cancelled".into())),
                            _ = tokio::time::sleep(Duration::from_millis(backoff_ms)) => {}
                        }
                        let _ = e;
                    }
                    Err(e) => return Err(e),
                }
            }
        }
        file.flush()
            .await
            .map_err(|e| MonarrError::Storage(format!("stream flush failed: {e}")))?;
        Ok(downloaded)
    }
    .await;

    if res.is_err() {
        let _ = tokio::fs::remove_file(dest).await;
    }
    res
}

fn parse_relative_published_text(raw: &str) -> Option<DateTime<Utc>> {
    let lower = raw.trim().to_ascii_lowercase();
    let num: i64 = lower
        .split_whitespace()
        .find_map(|tok| tok.parse::<i64>().ok())?;
    let now = Utc::now();
    if lower.contains("minute") {
        Some(now - ChronoDuration::minutes(num))
    } else if lower.contains("hour") {
        Some(now - ChronoDuration::hours(num))
    } else if lower.contains("day") {
        Some(now - ChronoDuration::days(num))
    } else if lower.contains("week") {
        Some(now - ChronoDuration::weeks(num))
    } else if lower.contains("month") {
        Some(now - ChronoDuration::days(num * 30))
    } else if lower.contains("year") {
        Some(now - ChronoDuration::days(num * 365))
    } else {
        None
    }
}

fn extract_text(val: Option<&Value>) -> Option<String> {
    let v = val?;
    if let Some(s) = v.get("simpleText").and_then(Value::as_str) {
        return Some(s.trim().to_string());
    }
    if let Some(runs) = v.get("runs").and_then(Value::as_array) {
        let s: String = runs
            .iter()
            .filter_map(|r| r.get("text").and_then(Value::as_str))
            .collect();
        if !s.trim().is_empty() {
            return Some(s.trim().to_string());
        }
    }
    None
}

fn collect_browse_videos(
    node: &Value,
    seen: &mut HashSet<String>,
    out: &mut Vec<YouTubeAtomEntry>,
    continuations: &mut Vec<String>,
    limit: usize,
) {
    if out.len() >= limit {
        return;
    }
    match node {
        Value::Object(map) => {
            if let Some(vr) = map
                .get("videoRenderer")
                .or_else(|| map.get("playlistVideoRenderer"))
                .or_else(|| map.get("gridVideoRenderer"))
            {
                if let Some(vid) = vr.get("videoId").and_then(Value::as_str) {
                    if is_valid_video_id(vid) && seen.insert(vid.to_string()) {
                        let title =
                            extract_text(vr.get("title")).unwrap_or_else(|| vid.to_string());
                        let thumbnail_url = vr
                            .get("thumbnail")
                            .and_then(|t| t.get("thumbnails"))
                            .and_then(Value::as_array)
                            .and_then(|a| a.last())
                            .and_then(|t| t.get("url"))
                            .and_then(Value::as_str)
                            .map(str::to_string);
                        let published_at = extract_text(vr.get("publishedTimeText"))
                            .and_then(|s| parse_relative_published_text(&s));
                        let is_short = vr
                            .get("navigationEndpoint")
                            .and_then(|e| e.get("reelWatchEndpoint"))
                            .is_some();
                        out.push(YouTubeAtomEntry {
                            video_id: vid.to_string(),
                            title,
                            url: format!("https://www.youtube.com/watch?v={vid}"),
                            published_at,
                            thumbnail_url,
                            description: None,
                            is_short,
                        });
                        if out.len() >= limit {
                            return;
                        }
                    }
                }
            }
            if let Some(token) = map
                .get("continuationCommand")
                .and_then(|c| c.get("token"))
                .and_then(Value::as_str)
            {
                if !token.is_empty() {
                    continuations.push(token.to_string());
                }
            }
            for v in map.values() {
                collect_browse_videos(v, seen, out, continuations, limit);
                if out.len() >= limit {
                    return;
                }
            }
        }
        Value::Array(arr) => {
            for v in arr {
                collect_browse_videos(v, seen, out, continuations, limit);
                if out.len() >= limit {
                    return;
                }
            }
        }
        _ => {}
    }
}

/// Fetch historical channel or playlist uploads via InnerTube `/youtubei/v1/browse` with pagination.
pub async fn fetch_channel_videos_innertube(
    http: &reqwest::Client,
    source_url: &str,
    limit: usize,
) -> Result<Vec<YouTubeAtomEntry>> {
    let limit = limit.clamp(1, 5000);
    let parsed_url = reqwest::Url::parse(source_url.trim())
        .map_err(|e| MonarrError::Parse(format!("invalid YouTube URL '{source_url}': {e}")))?;

    let mut browse_id: Option<String> = None;
    let mut params: Option<&str> = None;

    for (k, v) in parsed_url.query_pairs() {
        if k == "list" && !v.is_empty() {
            browse_id = Some(format!("VL{v}"));
            break;
        }
    }
    if browse_id.is_none() {
        let chan_re = Regex::new(r"/channel/(UC[A-Za-z0-9_-]{20,24})").ok();
        if let Some(cid) = chan_re
            .and_then(|r| r.captures(source_url))
            .and_then(|c| c.get(1))
            .map(|m| m.as_str().to_string())
        {
            browse_id = Some(cid);
            params = Some("EgZ2aWRlb3PyBgQKAjoA"); // Videos tab
        } else if let Some((cid, _)) = resolve_channel_innertube(http, source_url).await? {
            browse_id = Some(cid);
            params = Some("EgZ2aWRlb3PyBgQKAjoA");
        }
    }

    let Some(bid) = browse_id else {
        return Err(MonarrError::NotFound(format!(
            "youtube_innertube: could not determine browseId for '{source_url}'"
        )));
    };

    let client_ctx = json!({
        "client": {
            "clientName": "WEB",
            "clientVersion": "2.20241120.01.00",
            "hl": "en",
            "gl": "US"
        }
    });

    let mut seen = HashSet::new();
    let mut entries = Vec::new();
    let mut continuation: Option<String> = None;
    let mut pages = 0usize;

    loop {
        let mut body = json!({ "context": client_ctx });
        if let Some(ref tok) = continuation {
            body["continuation"] = Value::String(tok.clone());
        } else {
            body["browseId"] = Value::String(bid.clone());
            if let Some(p) = params {
                body["params"] = Value::String(p.to_string());
            }
        }

        let resp = http
            .post(INNERTUBE_BROWSE_URL)
            .header(reqwest::header::USER_AGENT, UA_WEB)
            .json(&body)
            .send()
            .await
            .map_err(|e| MonarrError::Network(format!("youtube browse request failed: {e}")))?;
        if !resp.status().is_success() {
            return Err(MonarrError::Network(format!(
                "youtube browse returned HTTP {}",
                resp.status()
            )));
        }
        let val: Value = resp
            .json()
            .await
            .map_err(|e| MonarrError::Network(format!("youtube browse invalid JSON: {e}")))?;

        let prev_len = entries.len();
        let mut next_tokens = Vec::new();
        collect_browse_videos(&val, &mut seen, &mut entries, &mut next_tokens, limit);
        pages += 1;

        if entries.len() >= limit || entries.len() == prev_len || pages >= 50 {
            break;
        }
        continuation = next_tokens.into_iter().next();
        if continuation.is_none() {
            break;
        }
    }

    Ok(entries)
}

/// Resolve `@handle` / `/c/...` / channel URL into `(channel_id, optional_title)` via InnerTube.
pub async fn resolve_channel_innertube(
    http: &reqwest::Client,
    url: &str,
) -> Result<Option<(String, Option<String>)>> {
    let body = json!({
        "context": {
            "client": {
                "clientName": "WEB",
                "clientVersion": "2.20241120.01.00",
                "hl": "en",
                "gl": "US"
            }
        },
        "url": url.trim()
    });
    let resp = http
        .post(INNERTUBE_RESOLVE_URL)
        .header(reqwest::header::USER_AGENT, UA_WEB)
        .json(&body)
        .send()
        .await
        .map_err(|e| MonarrError::Network(format!("youtube resolve_url failed: {e}")))?;
    if !resp.status().is_success() {
        return Ok(None);
    }
    let val: Value = resp.json().await.unwrap_or(Value::Null);
    let bid = val
        .get("endpoint")
        .and_then(|e| e.get("browseEndpoint"))
        .and_then(|b| b.get("browseId"))
        .and_then(Value::as_str)
        .map(str::to_string)
        .filter(|s| s.starts_with("UC") && s.len() >= 22);
    Ok(bid.map(|id| (id, None)))
}

fn parse_duration_text(raw: &str) -> Option<u64> {
    let parts: Option<Vec<u64>> = raw
        .trim()
        .split(':')
        .map(|p| p.trim().parse::<u64>().ok())
        .collect();
    let nums = parts?;
    match nums.as_slice() {
        [s] => Some(*s),
        [m, s] => Some(m.saturating_mul(60).saturating_add(*s)),
        [h, m, s] => Some(
            h.saturating_mul(3600)
                .saturating_add(m.saturating_mul(60))
                .saturating_add(*s),
        ),
        _ => None,
    }
}

fn collect_search_videos(
    node: &Value,
    seen: &mut HashSet<String>,
    out: &mut Vec<Value>,
    limit: usize,
) {
    if out.len() >= limit {
        return;
    }
    match node {
        Value::Object(map) => {
            if let Some(vr) = map.get("videoRenderer") {
                if let Some(vid) = vr.get("videoId").and_then(Value::as_str) {
                    if is_valid_video_id(vid) && seen.insert(vid.to_string()) {
                        let title =
                            extract_text(vr.get("title")).unwrap_or_else(|| vid.to_string());
                        let channel = extract_text(
                            vr.get("ownerText")
                                .or_else(|| vr.get("longBylineText"))
                                .or_else(|| vr.get("shortBylineText")),
                        )
                        .unwrap_or_default();
                        let duration_secs = extract_text(vr.get("lengthText"))
                            .and_then(|s| parse_duration_text(&s));
                        let upload_date =
                            extract_text(vr.get("publishedTimeText")).unwrap_or_default();
                        let raw_thumb = vr
                            .get("thumbnail")
                            .and_then(|t| t.get("thumbnails"))
                            .and_then(Value::as_array)
                            .and_then(|a| a.last())
                            .and_then(|t| t.get("url"))
                            .and_then(Value::as_str)
                            .map(str::trim)
                            .filter(|s| !s.is_empty());
                        let thumbnail_url = match raw_thumb {
                            Some(u) if u.starts_with("//") => format!("https:{u}"),
                            Some(u) if u.starts_with("http://") => {
                                u.replacen("http://", "https://", 1)
                            }
                            Some(u) => u.to_string(),
                            None => format!("https://i.ytimg.com/vi/{vid}/hqdefault.jpg"),
                        };
                        let webpage_url = format!("https://www.youtube.com/watch?v={vid}");
                        out.push(json!({
                            "video_id": vid,
                            "title": title,
                            "channel": channel,
                            "duration_secs": duration_secs,
                            "upload_date": upload_date,
                            "thumbnail_url": thumbnail_url,
                            "webpage_url": webpage_url,
                        }));
                        if out.len() >= limit {
                            return;
                        }
                    }
                }
            }
            for v in map.values() {
                collect_search_videos(v, seen, out, limit);
                if out.len() >= limit {
                    return;
                }
            }
        }
        Value::Array(arr) => {
            for v in arr {
                collect_search_videos(v, seen, out, limit);
                if out.len() >= limit {
                    return;
                }
            }
        }
        _ => {}
    }
}

/// Extract bounded video search candidates from an InnerTube `/youtubei/v1/search` response.
pub fn parse_innertube_search_response(val: &Value, limit: usize) -> Vec<Value> {
    let limit = limit.clamp(1, 10);
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(limit);
    collect_search_videos(val, &mut seen, &mut out, limit);
    out
}

/// Search YouTube via pure-Rust InnerTube `/youtubei/v1/search` (zero external `yt-dlp` binary).
pub async fn search_videos_innertube(
    http: &reqwest::Client,
    query: &str,
    limit: usize,
) -> Result<Vec<Value>> {
    let clean_query: String = query
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string();
    if clean_query.is_empty() {
        return Err(MonarrError::Parse("search query cannot be empty".into()));
    }
    let limit = limit.clamp(1, 10);
    let body = json!({
        "context": {
            "client": {
                "clientName": "WEB",
                "clientVersion": "2.20241120.01.00",
                "hl": "en",
                "gl": "US"
            }
        },
        "query": clean_query,
    });

    let mut resp = http
        .post(INNERTUBE_SEARCH_URL)
        .header(reqwest::header::USER_AGENT, UA_WEB)
        .timeout(Duration::from_secs(20))
        .json(&body)
        .send()
        .await
        .map_err(|e| MonarrError::Network(format!("youtube search request failed: {e}")))?;
    if !resp.status().is_success() {
        return Err(MonarrError::Network(format!(
            "youtube search returned HTTP {}",
            resp.status()
        )));
    }

    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| MonarrError::Network(format!("youtube search read failed: {e}")))?
    {
        let remaining = MAX_INNERTUBE_SEARCH_BYTES.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
    }

    let val: Value = serde_json::from_slice(&buf)
        .map_err(|e| MonarrError::Network(format!("youtube search invalid JSON: {e}")))?;
    Ok(parse_innertube_search_response(&val, limit))
}

fn normalize_yt_thumb(raw: Option<&str>) -> Option<String> {
    let u = raw.map(str::trim).filter(|s| !s.is_empty())?;
    if u.starts_with("//") {
        Some(format!("https:{u}"))
    } else if u.starts_with("http://") {
        Some(u.replacen("http://", "https://", 1))
    } else {
        Some(u.to_string())
    }
}

fn collect_search_channels(
    node: &Value,
    seen: &mut HashSet<String>,
    out: &mut Vec<Value>,
    limit: usize,
) {
    if out.len() >= limit {
        return;
    }
    match node {
        Value::Object(map) => {
            if let Some(cr) = map.get("channelRenderer") {
                if let Some(cid) = cr.get("channelId").and_then(Value::as_str) {
                    if !cid.is_empty() && seen.insert(cid.to_string()) {
                        let title =
                            extract_text(cr.get("title")).unwrap_or_else(|| cid.to_string());
                        let handle = cr
                            .pointer("/navigationEndpoint/browseEndpoint/canonicalBaseUrl")
                            .and_then(Value::as_str)
                            .map(|s| s.trim_start_matches('/').to_string())
                            .filter(|s| !s.is_empty());
                        let subs = extract_text(cr.get("subscriberCountText"))
                            .or_else(|| extract_text(cr.get("videoCountText")));
                        let subtitle = match (&handle, &subs) {
                            (Some(h), Some(s)) if h.starts_with('@') => format!("{h} · {s}"),
                            (Some(h), None) if h.starts_with('@') => h.clone(),
                            (_, Some(s)) => s.clone(),
                            _ => "YouTube Channel".to_string(),
                        };
                        let overview = extract_text(cr.get("descriptionSnippet"));
                        let raw_thumb = cr
                            .pointer("/thumbnail/thumbnails")
                            .and_then(Value::as_array)
                            .and_then(|a| a.last())
                            .and_then(|t| t.get("url"))
                            .and_then(Value::as_str);
                        let thumbnail_url = normalize_yt_thumb(raw_thumb);
                        let channel_url = format!("https://www.youtube.com/channel/{cid}");
                        out.push(json!({
                            "channel_id": cid,
                            "title": title,
                            "subtitle": subtitle,
                            "handle": handle,
                            "thumbnail_url": thumbnail_url,
                            "overview": overview,
                            "channel_url": channel_url,
                        }));
                        if out.len() >= limit {
                            return;
                        }
                    }
                }
            }
            for v in map.values() {
                collect_search_channels(v, seen, out, limit);
                if out.len() >= limit {
                    return;
                }
            }
        }
        Value::Array(arr) => {
            for v in arr {
                collect_search_channels(v, seen, out, limit);
                if out.len() >= limit {
                    return;
                }
            }
        }
        _ => {}
    }
}

fn collect_channels_from_videos(
    node: &Value,
    seen: &mut HashSet<String>,
    out: &mut Vec<Value>,
    limit: usize,
) {
    if out.len() >= limit {
        return;
    }
    match node {
        Value::Object(map) => {
            if let Some(vr) = map.get("videoRenderer") {
                let cid = vr
                    .pointer("/ownerText/runs/0/navigationEndpoint/browseEndpoint/browseId")
                    .or_else(|| {
                        vr.pointer(
                            "/longBylineText/runs/0/navigationEndpoint/browseEndpoint/browseId",
                        )
                    })
                    .and_then(Value::as_str)
                    .filter(|s| s.starts_with("UC"));
                if let Some(cid) = cid {
                    if seen.insert(cid.to_string()) {
                        let channel_title = extract_text(
                            vr.get("ownerText")
                                .or_else(|| vr.get("longBylineText"))
                                .or_else(|| vr.get("shortBylineText")),
                        )
                        .unwrap_or_else(|| cid.to_string());
                        let video_title = extract_text(vr.get("title"));
                        let raw_thumb = vr
                            .pointer("/channelThumbnailSupportedRenderers/channelThumbnailWithLinkRenderer/thumbnail/thumbnails")
                            .or_else(|| vr.pointer("/thumbnail/thumbnails"))
                            .and_then(Value::as_array)
                            .and_then(|a| a.last())
                            .and_then(|t| t.get("url"))
                            .and_then(Value::as_str);
                        let thumbnail_url = normalize_yt_thumb(raw_thumb);
                        let channel_url = format!("https://www.youtube.com/channel/{cid}");
                        out.push(json!({
                            "channel_id": cid,
                            "title": channel_title,
                            "subtitle": "YouTube Channel",
                            "handle": Value::Null,
                            "thumbnail_url": thumbnail_url,
                            "overview": video_title,
                            "channel_url": channel_url,
                        }));
                        if out.len() >= limit {
                            return;
                        }
                    }
                }
            }
            for v in map.values() {
                collect_channels_from_videos(v, seen, out, limit);
                if out.len() >= limit {
                    return;
                }
            }
        }
        Value::Array(arr) => {
            for v in arr {
                collect_channels_from_videos(v, seen, out, limit);
                if out.len() >= limit {
                    return;
                }
            }
        }
        _ => {}
    }
}

/// Extract deduplicated YouTube channels from an InnerTube `/youtubei/v1/search` response.
pub fn parse_innertube_channel_search_response(val: &Value, limit: usize) -> Vec<Value> {
    let limit = limit.clamp(1, 10);
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(limit);
    collect_search_channels(val, &mut seen, &mut out, limit);
    if out.len() < limit {
        collect_channels_from_videos(val, &mut seen, &mut out, limit);
    }
    out
}

/// Search YouTube channels via pure-Rust InnerTube `/youtubei/v1/search`.
pub async fn search_channels_innertube(
    http: &reqwest::Client,
    query: &str,
    limit: usize,
) -> Result<Vec<Value>> {
    let clean_query: String = query
        .chars()
        .filter(|c| !c.is_control())
        .collect::<String>()
        .trim()
        .to_string();
    if clean_query.is_empty() {
        return Err(MonarrError::Parse("search query cannot be empty".into()));
    }
    let limit = limit.clamp(1, 10);
    let body = json!({
        "context": {
            "client": {
                "clientName": "WEB",
                "clientVersion": "2.20241120.01.00",
                "hl": "en",
                "gl": "US"
            }
        },
        "query": clean_query,
    });

    let mut resp = http
        .post(INNERTUBE_SEARCH_URL)
        .header(reqwest::header::USER_AGENT, UA_WEB)
        .timeout(Duration::from_secs(8))
        .json(&body)
        .send()
        .await
        .map_err(|e| MonarrError::Network(format!("youtube channel search failed: {e}")))?;
    if !resp.status().is_success() {
        return Err(MonarrError::Network(format!(
            "youtube channel search returned HTTP {}",
            resp.status()
        )));
    }

    let mut buf = Vec::new();
    while let Some(chunk) = resp
        .chunk()
        .await
        .map_err(|e| MonarrError::Network(format!("youtube channel search read failed: {e}")))?
    {
        let remaining = MAX_INNERTUBE_SEARCH_BYTES.saturating_sub(buf.len());
        if remaining == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..chunk.len().min(remaining)]);
    }

    let val: Value = serde_json::from_slice(&buf)
        .map_err(|e| MonarrError::Network(format!("youtube channel search invalid JSON: {e}")))?;
    Ok(parse_innertube_channel_search_response(&val, limit))
}

#[allow(dead_code)]
fn _arc_keepalive(_a: Arc<()>) {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn extracts_video_ids_from_all_youtube_url_shapes() {
        assert_eq!(
            extract_video_id("https://www.youtube.com/watch?v=jNQXAC9IVRw&t=3s").as_deref(),
            Some("jNQXAC9IVRw")
        );
        assert_eq!(
            extract_video_id("https://youtu.be/jNQXAC9IVRw?si=abc").as_deref(),
            Some("jNQXAC9IVRw")
        );
        assert_eq!(
            extract_video_id("https://www.youtube.com/shorts/jNQXAC9IVRw").as_deref(),
            Some("jNQXAC9IVRw")
        );
        assert!(is_youtube_url(
            "https://www.youtube.com/watch?v=jNQXAC9IVRw"
        ));
        assert!(!is_youtube_url("https://vimeo.com/123456"));
    }

    #[test]
    fn selects_720p_avc1_and_mp4a_pair_from_innertube_response() {
        let payload = json!({
            "playabilityStatus": { "status": "OK" },
            "videoDetails": {
                "videoId": "dQw4w9WgXcQ",
                "title": "Test Video",
                "lengthSeconds": "213",
                "channelId": "UCuAXFkgsw1L7xaCfnd5JJOw",
                "author": "TestChannel",
                "shortDescription": "desc",
                "thumbnail": { "thumbnails": [{ "url": "https://i.ytimg.com/vi/dQw4w9WgXcQ/hqdefault.jpg" }] }
            },
            "microformat": {
                "playerMicroformatRenderer": { "publishDate": "2009-10-25" }
            },
            "streamingData": {
                "formats": [{
                    "itag": 18, "url": "https://cdn.example/18",
                    "mimeType": "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"",
                    "width": 640, "height": 360, "bitrate": 500000
                }],
                "adaptiveFormats": [
                    {
                        "itag": 137, "url": "https://cdn.example/137",
                        "mimeType": "video/mp4; codecs=\"avc1.640028\"",
                        "width": 1920, "height": 1080, "fps": 30, "bitrate": 4000000, "contentLength": "50000000"
                    },
                    {
                        "itag": 136, "url": "https://cdn.example/136",
                        "mimeType": "video/mp4; codecs=\"avc1.4d401f\"",
                        "width": 1280, "height": 720, "fps": 25, "bitrate": 1800000, "contentLength": "26455880"
                    },
                    {
                        "itag": 247, "url": "https://cdn.example/247",
                        "mimeType": "video/webm; codecs=\"vp9\"",
                        "width": 1280, "height": 720, "fps": 25, "bitrate": 1400000
                    },
                    {
                        "itag": 140, "url": "https://cdn.example/140",
                        "mimeType": "audio/mp4; codecs=\"mp4a.40.2\"",
                        "bitrate": 128000, "contentLength": "3449447"
                    }
                ]
            }
        });

        let meta = parse_innertube_player_response("dQw4w9WgXcQ", UA_ANDROID_VR, &payload).unwrap();
        assert_eq!(meta.duration_secs, Some(213));
        assert!(meta.upload_date.is_some());

        let sel = select_best_streams(&meta, "720p", "avc1", "m4a").unwrap();
        match sel {
            SelectedStreams::SeparateAv { video, audio, .. } => {
                assert_eq!(video.itag, 136);
                assert_eq!(audio.itag, 140);
            }
            other => panic!("expected SeparateAv, got {other:?}"),
        }

        let audio_only = select_best_streams(&meta, "audio", "any", "m4a").unwrap();
        assert!(matches!(audio_only, SelectedStreams::AudioOnly { .. }));
    }

    #[test]
    fn collects_videos_and_continuation_from_innertube_browse_json() {
        let sample = json!({
            "contents": {
                "twoColumnBrowseResultsRenderer": {
                    "tabs": [{
                        "tabRenderer": {
                            "content": {
                                "richGridRenderer": {
                                    "contents": [
                                        {
                                            "richItemRenderer": {
                                                "content": {
                                                    "videoRenderer": {
                                                        "videoId": "RH9qr5iXpIA",
                                                        "title": { "runs": [{ "text": "Blippi Episode 1" }] },
                                                        "publishedTimeText": { "simpleText": "2 days ago" },
                                                        "thumbnail": { "thumbnails": [{ "url": "https://i.ytimg.com/vi/RH9qr5iXpIA/hqdefault.jpg" }] }
                                                    }
                                                }
                                            }
                                        },
                                        {
                                            "continuationItemRenderer": {
                                                "continuationEndpoint": {
                                                    "continuationCommand": { "token": "CONT_TOKEN_123" }
                                                }
                                            }
                                        }
                                    ]
                                }
                            }
                        }
                    }]
                }
            }
        });
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        let mut tokens = Vec::new();
        collect_browse_videos(&sample, &mut seen, &mut out, &mut tokens, 50);
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].video_id, "RH9qr5iXpIA");
        assert_eq!(out[0].title, "Blippi Episode 1");
        assert_eq!(tokens, vec!["CONT_TOKEN_123"]);
    }

    #[test]
    fn parses_innertube_search_results_and_durations() {
        assert_eq!(parse_duration_text("4:13"), Some(253));
        assert_eq!(parse_duration_text("1:02:03"), Some(3723));
        assert_eq!(parse_duration_text("LIVE"), None);

        let payload = json!({
            "contents": {
                "twoColumnSearchResultsRenderer": {
                    "primaryContents": {
                        "sectionListRenderer": {
                            "contents": [{
                                "itemSectionRenderer": {
                                    "contents": [
                                        {
                                            "videoRenderer": {
                                                "videoId": "RH9qr5iXpIA",
                                                "title": { "runs": [{ "text": "Blippi Visits the Fire Station" }] },
                                                "ownerText": { "runs": [{ "text": "Blippi - Educational Videos for Kids" }] },
                                                "lengthText": { "simpleText": "14:05" },
                                                "publishedTimeText": { "simpleText": "2 years ago" },
                                                "thumbnail": { "thumbnails": [{ "url": "//i.ytimg.com/vi/RH9qr5iXpIA/hq720.jpg" }] }
                                            }
                                        },
                                        {
                                            "videoRenderer": {
                                                "videoId": "RH9qr5iXpIA",
                                                "title": { "runs": [{ "text": "Duplicate should be skipped" }] }
                                            }
                                        }
                                    ]
                                }
                            }]
                        }
                    }
                }
            }
        });
        let rows = parse_innertube_search_response(&payload, 5);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["video_id"], "RH9qr5iXpIA");
        assert_eq!(rows[0]["title"], "Blippi Visits the Fire Station");
        assert_eq!(rows[0]["channel"], "Blippi - Educational Videos for Kids");
        assert_eq!(rows[0]["duration_secs"], 845);
        assert_eq!(rows[0]["upload_date"], "2 years ago");
        assert_eq!(
            rows[0]["thumbnail_url"],
            "https://i.ytimg.com/vi/RH9qr5iXpIA/hq720.jpg"
        );
        assert_eq!(
            rows[0]["webpage_url"],
            "https://www.youtube.com/watch?v=RH9qr5iXpIA"
        );
    }

    #[test]
    fn parses_and_deduplicates_innertube_channel_search_results() {
        let payload = json!({
            "contents": {
                "twoColumnSearchResultsRenderer": {
                    "primaryContents": {
                        "sectionListRenderer": {
                            "contents": [{
                                "itemSectionRenderer": {
                                    "contents": [
                                        {
                                            "channelRenderer": {
                                                "channelId": "UC5PYHgAzJ1wLEidB58SK6Xw",
                                                "title": { "simpleText": "Blippi - Educational Videos for Kids" },
                                                "subscriberCountText": { "simpleText": "22M subscribers" },
                                                "descriptionSnippet": { "runs": [{ "text": "Learn with Blippi!" }] },
                                                "navigationEndpoint": { "browseEndpoint": { "canonicalBaseUrl": "/@Blippi" } },
                                                "thumbnail": { "thumbnails": [{ "url": "//yt3.ggpht.com/blippi=s176" }] }
                                            }
                                        },
                                        {
                                            "videoRenderer": {
                                                "videoId": "RH9qr5iXpIA",
                                                "title": { "runs": [{ "text": "Blippi Visits the Fire Station" }] },
                                                "ownerText": {
                                                    "runs": [{
                                                        "text": "Blippi - Educational Videos for Kids",
                                                        "navigationEndpoint": { "browseEndpoint": { "browseId": "UC5PYHgAzJ1wLEidB58SK6Xw" } }
                                                    }]
                                                }
                                            }
                                        }
                                    ]
                                }
                            }]
                        }
                    }
                }
            }
        });
        let rows = parse_innertube_channel_search_response(&payload, 5);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["channel_id"], "UC5PYHgAzJ1wLEidB58SK6Xw");
        assert_eq!(rows[0]["title"], "Blippi - Educational Videos for Kids");
        assert_eq!(rows[0]["subtitle"], "@Blippi · 22M subscribers");
        assert_eq!(
            rows[0]["channel_url"],
            "https://www.youtube.com/channel/UC5PYHgAzJ1wLEidB58SK6Xw"
        );
        assert_eq!(
            rows[0]["thumbnail_url"],
            "https://yt3.ggpht.com/blippi=s176"
        );
    }
}
