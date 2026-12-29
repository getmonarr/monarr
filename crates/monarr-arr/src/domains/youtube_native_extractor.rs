#![forbid(unsafe_code)]

//! Pure-Rust YouTube InnerTube extractor, DASH stream selector, chunked Range downloader,
//! and channel/playlist backfill client replacing external `yt-dlp` for YouTube sources.

use crate::domains::feeds::YouTubeAtomEntry;
use crate::domains::youtube::is_valid_channel_id;
use chrono::{DateTime, Duration as ChronoDuration, NaiveDate, Utc};
use monarr_core::{MonarrError, Result};
use regex::Regex;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, LazyLock};
use std::time::Duration;
use tokio::io::AsyncWriteExt;
use tokio_util::sync::CancellationToken;

#[path = "youtube_selector.rs"]
mod selector;
pub(super) use selector::FormatSelector;

const INNERTUBE_PLAYER_URL: &str = "https://www.youtube.com/youtubei/v1/player?prettyPrint=false";
const INNERTUBE_BROWSE_URL: &str = "https://www.youtube.com/youtubei/v1/browse?prettyPrint=false";
const INNERTUBE_SEARCH_URL: &str = "https://www.youtube.com/youtubei/v1/search?prettyPrint=false";
const INNERTUBE_RESOLVE_URL: &str =
    "https://www.youtube.com/youtubei/v1/navigation/resolve_url?prettyPrint=false";
const MAX_INNERTUBE_JSON_BYTES: usize = 8 * 1024 * 1024;
const MAX_STREAM_BYTES_WITHOUT_LENGTH: u64 = 2 * 1024 * 1024 * 1024;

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
    #[serde(default)]
    pub audio_channels: Option<u32>,
    #[serde(default)]
    pub average_bitrate: Option<u64>,
    #[serde(default)]
    pub quality_rank: Option<u8>,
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
    /// Ranking or trying another choice requires all competing formats.
    /// Old serialized responses must defer those decisions.
    #[serde(default)]
    pub complete_for_selection: bool,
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
        if is_player_host(&host) {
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

fn is_player_host(host: &str) -> bool {
    host == "youtube.com"
        || host.ends_with(".youtube.com")
        || matches!(host, "youtube-nocookie.com" | "www.youtube-nocookie.com")
}

pub fn is_youtube_url(raw: &str) -> bool {
    if let Ok(u) = reqwest::Url::parse(raw.trim()) {
        if let Some(host) = u.host_str() {
            let h = host.to_ascii_lowercase();
            return is_player_host(&h) || h == "youtu.be" || h == "www.youtu.be";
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
    mime_type
        .split(';')
        .skip(1)
        .find_map(|part| {
            let (key, raw) = part.split_once('=')?;
            let value = raw.trim();
            key.trim().eq_ignore_ascii_case("codecs").then(|| {
                value
                    .strip_prefix('"')
                    .and_then(|v| v.strip_suffix('"'))
                    .unwrap_or(value)
                    .trim()
                    .to_string()
            })
        })
        .unwrap_or_default()
}

// YouTube's named quality tier precedes resolution in yt-dlp's sort.
// Some audio-only entries carry a generic "tiny" video quality.
fn selector_quality(v: &Value, itag: u32) -> Option<u8> {
    let quality = v.get("quality").and_then(Value::as_str).unwrap_or("");
    let tier = if itag == 17 {
        "tiny"
    } else if matches!(quality, "" | "tiny") {
        v.get("audioQuality")
            .and_then(Value::as_str)
            .filter(|s| !s.is_empty())
            .unwrap_or(quality)
    } else {
        quality
    };
    [
        "tiny",
        "audio_quality_ultralow",
        "audio_quality_low",
        "audio_quality_medium",
        "audio_quality_high",
        "small",
        "medium",
        "large",
        "hd720",
        "hd1080",
        "hd1440",
        "hd2160",
        "hd2880",
        "highres",
    ]
    .iter()
    .position(|name| name.eq_ignore_ascii_case(tier))
    .map(|i| i as u8)
}

fn parse_format(v: &Value, is_progressive: bool) -> Option<NativeStreamFormat> {
    if v.get("drmFamilies").is_some() || v.get("licenseInfos").is_some() {
        return None;
    }
    let url = v.get("url").and_then(Value::as_str)?.trim().to_string();
    if url.is_empty() {
        return None;
    }
    let itag = u32::try_from(v.get("itag").and_then(Value::as_u64)?)
        .ok()
        .filter(|&id| id != 0)?;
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
    let dimension = |name: &str| match v.get(name) {
        None => Some(None),
        Some(value) => u32::try_from(value.as_u64()?)
            .ok()
            .filter(|&v| v != 0)
            .map(Some),
    };
    let width = dimension("width")?;
    let height = dimension("height")?;
    let fps = dimension("fps")?;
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
        audio_channels: dimension("audioChannels")?,
        average_bitrate: v
            .get("averageBitrate")
            .and_then(Value::as_u64)
            .filter(|n| *n > 0),
        quality_rank: selector_quality(v, itag),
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

    if vd
        .get("videoId")
        .and_then(Value::as_str)
        .is_some_and(|id| id != video_id)
    {
        return Err(MonarrError::Policy(
            "YouTube returned a different video.".into(),
        ));
    }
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

    // Do not turn an omitted ciphered format, manifest or language variant
    // into a false "unavailable" and silently choose the next alternative.
    let complete = |name: &str, count: usize| match sd.get(name) {
        None => true,
        Some(Value::Array(entries)) => {
            entries.len() == count
                && entries.iter().all(|f| {
                    f.get("audioTrack").is_none()
                        && f.get("drmFamilies").is_none()
                        && f.get("isDrc").and_then(Value::as_bool) != Some(true)
                })
        }
        _ => false,
    };
    let complete_for_selection = sd.get("dashManifestUrl").is_none()
        && sd.get("hlsManifestUrl").is_none()
        && complete("formats", progressive_formats.len())
        && complete("adaptiveFormats", adaptive_formats.len());
    Ok(NativePlayerMetadata {
        complete_for_selection,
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
    fetch_player_language(http, url_or_id, None).await
}

fn matches_audio_track(format: &Value, language: &str) -> bool {
    if format["mimeType"]
        .as_str()
        .is_some_and(|mime| mime.starts_with("video/"))
    {
        return true;
    }
    format["audioTrack"]["id"]
        .as_str()
        .and_then(|id| id.split(['.', '-']).next())
        .is_some_and(|code| code.eq_ignore_ascii_case(language))
}

pub(super) async fn fetch_player_language(
    http: &reqwest::Client,
    url_or_id: &str,
    language: Option<&str>,
) -> Result<NativePlayerMetadata> {
    fetch_for_job(http, url_or_id, language, None, None).await
}

pub(super) async fn fetch_for_job(
    http: &reqwest::Client,
    url_or_id: &str,
    language: Option<&str>,
    watch: Option<&Value>,
    endpoint: Option<&str>,
) -> Result<NativePlayerMetadata> {
    let video_id = extract_video_id(url_or_id).ok_or_else(|| {
        MonarrError::Parse(format!(
            "could not extract YouTube video ID from '{url_or_id}'"
        ))
    })?;
    let parse = |id: &str, agent: &str, response: &Value| {
        let Some(code) = language else {
            return parse_innertube_player_response(id, agent, response);
        };
        // Progressive streams cannot prove an independent audio identity.
        let mut filtered = response.clone();
        if let Some(sd) = filtered
            .get_mut("streamingData")
            .and_then(Value::as_object_mut)
        {
            sd.remove("formats");
            if let Some(formats) = sd.get_mut("adaptiveFormats").and_then(Value::as_array_mut) {
                formats.retain(|format| matches_audio_track(format, code));
                if !formats.iter().any(|f| {
                    f["mimeType"]
                        .as_str()
                        .is_some_and(|mime| mime.starts_with("audio/"))
                }) {
                    return Err(MonarrError::Policy(format!(
                        "No confirmed {code} audio track."
                    )));
                }
            }
        }
        parse_innertube_player_response(id, agent, &filtered)
    };
    // A manifest may be the only source of direct URLs. Keep the original
    // player identity, duration and policy checks when adding its tracks.
    let resolve = |id: &str, agent: &str, response: &Value| match parse(id, agent, response) {
        Ok(meta) => Ok(Ok(meta)),
        Err(err)
            if response["playabilityStatus"]["status"] == "OK"
                && response["videoDetails"]["videoId"] == id
                && response["streamingData"]["dashManifestUrl"].is_string()
                && !matches!(err, MonarrError::Policy(_)) =>
        {
            Ok(Err((response.clone(), agent.to_owned())))
        }
        Err(err) => Err(err),
    };
    let candidate =
        match watch.and_then(|response| resolve(&video_id, "Mozilla/5.0", response).ok()) {
            Some(data) => data,
            None => {
                fetch_player_data(
                    http,
                    endpoint.unwrap_or(INNERTUBE_PLAYER_URL),
                    &video_id,
                    resolve,
                )
                .await?
            }
        };
    let (mut player, agent) = match candidate {
        Ok(meta) => return Ok(meta),
        Err(data) => data,
    };
    let url = validate_youtube_cdn_url(
        player["streamingData"]["dashManifestUrl"]
            .as_str()
            .unwrap_or_default(),
    )?;
    let response =
        send_youtube_cdn_get_with_redirects(http, &url, &agent, None, Duration::from_secs(20))
            .await?;
    if !response.status().is_success() {
        return Err(MonarrError::Network("DASH manifest unavailable".into()));
    }
    let base = response.url().clone();
    let bytes = monarr_kernel::http::read_bounded_bytes(response, 2 * 1024 * 1024).await?;
    let xml = std::str::from_utf8(&bytes)
        .map_err(|_| MonarrError::Parse("Invalid DASH encoding".into()))?;
    player["streamingData"]["adaptiveFormats"] = Value::Array(dash_files(xml, &base)?);
    parse(&video_id, &agent, &player)
}

/// A single-file DASH representation is a complete MP4. Its indexRange
/// describes the index only, not the media bytes to download.
fn dash_files(xml: &str, base: &reqwest::Url) -> Result<Vec<Value>> {
    let unsupported =
        || MonarrError::Policy("Expected clear, static, single-file MP4 DASH tracks.".into());
    if xml.contains("ContentProtection")
        || xml.contains("SegmentTemplate")
        || xml.contains("SegmentList")
    {
        return Err(unsupported());
    }
    let manifest = containr::dash::parse_mpd(xml).map_err(|_| unsupported())?;
    let [period] = manifest.periods.as_slice() else {
        return Err(unsupported());
    };
    if manifest.mpd_type != containr::dash::MpdType::Static {
        return Err(unsupported());
    }
    let root = match manifest.base_url.as_deref() {
        Some(url) => base.join(url).map_err(|_| unsupported())?,
        None => base.clone(),
    };
    let mut formats = Vec::new();
    let mut ids = HashSet::new();
    for set in &period.adaptation_sets {
        let Some(mime @ ("audio/mp4" | "video/mp4")) = set.mime_type.as_deref() else {
            continue;
        };
        for rep in &set.representations {
            if formats.len() >= 256
                || rep
                    .init_segment
                    .as_ref()
                    .is_some_and(|init| init.uri.is_some())
            {
                return Err(unsupported());
            }
            let url = root
                .join(rep.base_url.as_deref().ok_or_else(unsupported)?)
                .map_err(|_| unsupported())?;
            validate_youtube_cdn_url(url.as_str())?;
            let id = rep.id.parse::<u32>().map_err(|_| unsupported())?;
            if !ids.insert(id) || id == 0 || rep.codecs.is_empty() {
                return Err(unsupported());
            }
            let mut format = json!({"itag":id,"url":url.as_str(),"bitrate":rep.bandwidth,"mimeType":format!("{mime}; codecs=\"{}\"",rep.codecs.join(", "))});
            if let Some(width) = rep.width {
                format["width"] = json!(width);
            }
            if let Some(height) = rep.height {
                format["height"] = json!(height);
            }
            if let Some((n, d)) = rep.frame_rate.filter(|(_, d)| *d != 0) {
                format["fps"] = json!((n as f64 / d as f64).round() as u32);
            }
            if let Some(lang) = set.lang.as_ref().filter(|_| mime == "audio/mp4") {
                format["audioTrack"] = json!({"id":lang});
            }
            formats.push(format);
        }
    }
    if formats.is_empty() {
        return Err(unsupported());
    }
    Ok(formats)
}

#[test]
fn static_dash_files_obey_cdn_and_protection_policy() {
    let url = reqwest::Url::parse("https://example.googlevideo.com/playlist.mpd").unwrap();
    let xml = r#"<MPD type="static"><Period><AdaptationSet mimeType="audio/mp4" lang="en"><Representation id="140" bandwidth="128000" codecs="mp4a.40.2"><BaseURL>audio.mp4</BaseURL><SegmentBase indexRange="1-20"/></Representation></AdaptationSet></Period></MPD>"#;
    let rows = dash_files(xml, &url).unwrap();
    assert_eq!(rows[0]["url"], "https://example.googlevideo.com/audio.mp4");
    assert!(dash_files(
        &xml.replace("audio.mp4", "https://invalid.example/file"),
        &url
    )
    .is_err());
    assert!(dash_files(
        &xml.replace("<Period>", "<Period><ContentProtection/>"),
        &url
    )
    .is_err());
}

/// Resolve a selected search result without requiring a playable media stream.
pub(super) async fn fetch_video_owner(
    http: &reqwest::Client,
    video_id: &str,
) -> Result<(String, String)> {
    fetch_video_owner_at(http, video_id, INNERTUBE_PLAYER_URL).await
}

pub(super) async fn fetch_video_owner_at(
    http: &reqwest::Client,
    video_id: &str,
    player_url: &str,
) -> Result<(String, String)> {
    if !is_valid_video_id(video_id) {
        return Err(MonarrError::Parse("invalid YouTube video ID".into()));
    }
    fetch_player_data(http, player_url, video_id, |id, _, val| {
        parse_video_owner(id, val)
    })
    .await
}

/// No streams or signatures are required to verify a catalog candidate.
pub(super) async fn episode_video_details(
    http: &reqwest::Client,
    video_id: &str,
    player_url: Option<&str>,
) -> Result<(String, String, String, u64)> {
    fetch_player_data(
        http,
        player_url.unwrap_or(INNERTUBE_PLAYER_URL),
        video_id,
        |id, _, val| {
            let (owner, _) = parse_video_owner(id, val)?;
            let details = &val["videoDetails"];
            if details["isLive"] == true || details["isUpcoming"] == true {
                return Err(MonarrError::Policy(
                    "YouTube video has not finished airing.".into(),
                ));
            }
            let metadata = &val["microformat"]["playerMicroformatRenderer"];
            let date = ["uploadDate", "publishDate"]
                .into_iter()
                .filter_map(|field| metadata[field].as_str().and_then(parse_upload_date_str))
                .next()
                .map(|dt| dt.format("%Y%m%d").to_string())
                .unwrap_or_default();
            let duration = details["lengthSeconds"]
                .as_u64()
                .or_else(|| details["lengthSeconds"].as_str()?.parse().ok())
                .unwrap_or_default();
            Ok((
                owner,
                details["title"].as_str().unwrap_or_default().to_owned(),
                date,
                duration,
            ))
        },
    )
    .await
}

fn parse_video_owner(video_id: &str, val: &Value) -> Result<(String, String)> {
    let details = &val["videoDetails"];
    if details["videoId"].as_str().is_some_and(|id| id != video_id) {
        return Err(MonarrError::Policy(
            "YouTube returned a different video.".into(),
        ));
    }
    if details["videoId"].as_str() != Some(video_id) {
        return Err(MonarrError::Network(
            "YouTube did not identify the selected video".into(),
        ));
    }
    let metadata = &val["microformat"]["playerMicroformatRenderer"];
    let owner = details["channelId"].as_str();
    let external = metadata["externalChannelId"].as_str();
    if owner.zip(external).is_some_and(|(a, b)| a != b)
        || owner
            .or(external)
            .is_some_and(|id| !is_valid_channel_id(id))
    {
        return Err(MonarrError::Policy(
            "YouTube returned conflicting or invalid uploader details.".into(),
        ));
    }
    let channel_id = owner
        .or(external)
        .ok_or_else(|| MonarrError::Network("YouTube did not identify a unique channel".into()))?;
    let name = [
        details["author"].as_str(),
        metadata["ownerChannelName"].as_str(),
    ]
    .into_iter()
    .flatten()
    .map(str::trim)
    .find(|s| !s.is_empty() && !s.contains(char::is_control))
    .unwrap_or(channel_id);
    Ok((channel_id.to_string(), name.to_string()))
}

async fn fetch_player_data<T>(
    http: &reqwest::Client,
    player_url: &str,
    video_id: &str,
    parse: impl Fn(&str, &str, &Value) -> Result<T>,
) -> Result<T> {
    let mut errors = Vec::new();
    for profile in innertube_player_profiles() {
        let body = json!({
            "videoId": video_id,
            "context": profile.context,
            "contentCheckOk": true,
            "racyCheckOk": true,
        });
        let resp = match http
            .post(player_url)
            .header(reqwest::header::USER_AGENT, profile.user_agent)
            .json(&body)
            .send()
            .await
        {
            Ok(r) => r,
            Err(e) => {
                errors.push(format!(
                    "{}: {}",
                    profile.name,
                    monarr_kernel::http::redact_error(&e)
                ));
                continue;
            }
        };
        if !resp.status().is_success() {
            errors.push(format!("{}: HTTP {}", profile.name, resp.status()));
            continue;
        }
        let val: Value =
            match monarr_kernel::http::read_bounded_json::<Value>(resp, MAX_INNERTUBE_JSON_BYTES)
                .await
            {
                Ok(v) => v,
                Err(e) => {
                    errors.push(format!("{}: invalid JSON: {e}", profile.name));
                    continue;
                }
            };
        match parse(video_id, profile.user_agent, &val) {
            Ok(meta) => return Ok(meta),
            Err(e @ MonarrError::Policy(_)) => return Err(e),
            Err(e) => errors.push(format!("{}: {e}", profile.name)),
        }
    }

    // Use the public watch page only for the production endpoint, never for
    // a caller-specified player. The same identity and format checks apply.
    if player_url == INNERTUBE_PLAYER_URL {
        if let Some((_, player)) = monarr_kernel::youtube::watch_player(video_id).await {
            return parse(video_id, "Mozilla/5.0", &player);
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

/// Final validation is shared by exact IDs and ranked expressions.
struct ItagSelector {
    first: u32,
    audio: Option<u32>,
}

impl ItagSelector {
    pub(super) fn select(
        self,
        meta: &NativePlayerMetadata,
        audio_only: bool,
    ) -> Result<SelectedStreams> {
        let unavailable = || {
            MonarrError::Parse(
                "explicit YouTube format unavailable, ambiguous or incompatible with native MP4"
                    .into(),
            )
        };
        if meta.is_live {
            return Err(unavailable());
        }
        // Multiple tracks with the same itag (for example, dubbed audio)
        // require a richer selector. Never substitute another bitrate or language.
        let find = |id| {
            let mut formats = meta
                .adaptive_formats
                .iter()
                .chain(&meta.progressive_formats)
                .filter(|f| f.itag == id);
            let stream = formats.next()?;
            validate_youtube_cdn_url(&stream.url).ok()?;
            (formats.next().is_none()).then_some(stream)
        };
        let has_type = |f: &NativeStreamFormat, expected: &str| {
            f.mime_type
                .split(';')
                .next()
                .is_some_and(|mime| mime.trim().eq_ignore_ascii_case(expected))
        };
        let has_aac = |f: &NativeStreamFormat| {
            f.codecs.split(',').any(|codec| {
                matches!(
                    codec.trim().to_ascii_lowercase().as_str(),
                    "mp4a.40.2" | "mp4a.40.5" | "mp4a.40.29"
                )
            })
        };
        let is_aac =
            |f: &NativeStreamFormat| !f.is_progressive && has_type(f, "audio/mp4") && has_aac(f);
        let first = find(self.first).ok_or_else(unavailable)?;
        let user_agent = meta.user_agent.clone();
        match self.audio {
            Some(id) if !audio_only && !first.is_progressive && has_type(first, "video/mp4") => {
                let audio = find(id).filter(|f| is_aac(f)).ok_or_else(unavailable)?;
                Ok(SelectedStreams::SeparateAv {
                    video: first.clone(),
                    audio: audio.clone(),
                    user_agent,
                })
            }
            None if audio_only && is_aac(first) => Ok(SelectedStreams::AudioOnly {
                audio: first.clone(),
                user_agent,
            }),
            None if !audio_only
                && first.is_progressive
                && has_aac(first)
                && has_type(first, "video/mp4") =>
            {
                Ok(SelectedStreams::Progressive {
                    stream: first.clone(),
                    user_agent,
                })
            }
            _ => Err(unavailable()),
        }
    }
}

fn is_allowed_youtube_cdn_host(host: &str) -> bool {
    let h = host.trim_end_matches('.').to_ascii_lowercase();
    matches!(
        h.as_str(),
        "googlevideo.com" | "youtube.com" | "ytimg.com" | "youtu.be"
    ) || h.ends_with(".googlevideo.com")
        || h.ends_with(".youtube.com")
        || h.ends_with(".ytimg.com")
}

/// Validate that a YouTube native stream URL uses HTTPS, carries no userinfo or custom port,
/// resolves to a public IP (rejecting literal private/loopback/metadata IPs), and targets an
/// official YouTube CDN domain.
pub fn validate_youtube_cdn_url(raw: &str) -> Result<reqwest::Url> {
    let parsed = monarr_kernel::http::validate_http_url_with_policy(
        raw,
        monarr_kernel::http::IpScopePolicy::PublicOnly,
    )?;
    if parsed.scheme() != "https" {
        return Err(MonarrError::Policy(
            "youtube stream URL must use https".into(),
        ));
    }
    if !parsed.username().is_empty() || parsed.password().is_some() || parsed.port().is_some() {
        return Err(MonarrError::Policy(
            "youtube stream URL cannot include userinfo or custom port".into(),
        ));
    }
    let host = parsed.host_str().unwrap_or_default();
    if !is_allowed_youtube_cdn_host(host) {
        return Err(MonarrError::Policy(format!(
            "youtube stream host '{host}' is not an allowed YouTube CDN domain"
        )));
    }
    Ok(parsed)
}

/// Select the best MP4/AAC adaptive pair (or progressive/audio fallback) matching preset constraints.
pub fn select_best_streams(
    meta: &NativePlayerMetadata,
    quality: &str,
    video_codec: &str,
    audio_format: &str,
) -> Result<SelectedStreams> {
    if meta.is_live {
        return Err(MonarrError::Parse(
            "cannot select direct MP4 streams for live broadcast".into(),
        ));
    }
    let af_norm = audio_format.trim().to_ascii_lowercase();
    if !af_norm.is_empty() && !matches!(af_norm.as_str(), "any" | "m4a" | "mp4" | "aac") {
        return Err(MonarrError::Parse(format!(
            "unsupported native audio format '{audio_format}'"
        )));
    }
    let ua = meta.user_agent.clone();
    let best_audio = meta
        .adaptive_formats
        .iter()
        .filter(|f| {
            f.is_audio
                && f.mime_type.to_ascii_lowercase().starts_with("audio/mp4")
                && f.codecs.to_ascii_lowercase().contains("mp4a")
                && validate_youtube_cdn_url(&f.url).is_ok()
        })
        .max_by_key(|f| f.bitrate)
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
            "no audio/mp4 AAC adaptive stream available for audio-only selection".into(),
        ));
    }

    let max_h = parse_max_height(quality).unwrap_or(1080);
    let explicit_codec =
        !(video_codec.trim().is_empty() || video_codec.eq_ignore_ascii_case("any"));
    let wanted_codec = if explicit_codec {
        video_codec.trim()
    } else {
        // Prefer H.264/avc1 in pure-Rust MP4 remuxer unless user explicitly picks another codec
        "avc1"
    };

    let pick_video = |strict_codec: bool| -> Option<NativeStreamFormat> {
        let mp4_videos: Vec<&NativeStreamFormat> = meta
            .adaptive_formats
            .iter()
            .filter(|f| {
                f.is_video
                    && f.mime_type.to_ascii_lowercase().starts_with("video/mp4")
                    && (!strict_codec || codec_matches(&f.codecs, wanted_codec))
                    && validate_youtube_cdn_url(&f.url).is_ok()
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

    let best_video = if explicit_codec {
        pick_video(true)
    } else {
        pick_video(true).or_else(|| pick_video(false))
    };
    if let (Some(video), Some(audio)) = (best_video, best_audio) {
        return Ok(SelectedStreams::SeparateAv {
            video,
            audio,
            user_agent: ua,
        });
    }

    let compatible_prog = |f: &&NativeStreamFormat| {
        f.mime_type.to_ascii_lowercase().starts_with("video/mp4")
            && f.codecs.to_ascii_lowercase().contains("mp4a")
            && (!explicit_codec || codec_matches(&f.codecs, wanted_codec))
            && validate_youtube_cdn_url(&f.url).is_ok()
    };
    if let Some(prog) = meta
        .progressive_formats
        .iter()
        .filter(compatible_prog)
        .filter(|f| f.height.unwrap_or(0) <= max_h)
        .max_by_key(|f| (f.height.unwrap_or(0), f.bitrate))
        .or_else(|| meta.progressive_formats.iter().find(compatible_prog))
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

async fn read_bounded_range_chunk(
    mut resp: reqwest::Response,
    downloaded: u64,
    total: u64,
    expected_len: u64,
    cancel: &CancellationToken,
) -> Result<Vec<u8>> {
    let st = resp.status();
    if !(st.is_success() || st == reqwest::StatusCode::PARTIAL_CONTENT) {
        return Err(MonarrError::Network(format!(
            "range request returned HTTP {st}"
        )));
    }
    if downloaded > 0 && st != reqwest::StatusCode::PARTIAL_CONTENT {
        return Err(MonarrError::Network(format!(
            "range request ignored by server (HTTP {st})"
        )));
    }
    if st != reqwest::StatusCode::PARTIAL_CONTENT && total > CHUNK_SIZE_BYTES {
        return Err(MonarrError::Network(format!(
            "range request returned HTTP {st} instead of 206 for multi-chunk stream ({total} bytes)"
        )));
    }
    if resp.content_length().is_some_and(|cl| cl > expected_len) {
        return Err(MonarrError::Network(format!(
            "range chunk Content-Length exceeded requested length ({expected_len})"
        )));
    }
    let init_cap = (expected_len as usize).min(64 * 1024);
    let mut chunk_bytes = Vec::with_capacity(init_cap);
    while let Some(b) = tokio::select! {
        _ = cancel.cancelled() => return Err(MonarrError::Policy("download cancelled".into())),
        part = resp.chunk() => part.map_err(|e| MonarrError::Network(format!("range chunk read failed: {}", monarr_kernel::http::redact_error(&e))))?,
    } {
        let next_len = (chunk_bytes.len() as u64).saturating_add(b.len() as u64);
        if next_len > expected_len {
            return Err(MonarrError::Network(format!(
                "range chunk exceeded requested length ({next_len} > {expected_len})"
            )));
        }
        chunk_bytes.extend_from_slice(&b);
    }
    Ok(chunk_bytes)
}

const MAX_YOUTUBE_CDN_REDIRECT_HOPS: usize = 5;

fn resolve_and_validate_youtube_cdn_redirect(
    current: &reqwest::Url,
    location_raw: &str,
) -> Result<reqwest::Url> {
    let trimmed = location_raw.trim();
    if trimmed.is_empty() {
        return Err(MonarrError::Network(
            "YouTube CDN redirect missing Location header".into(),
        ));
    }
    let next = current
        .join(trimmed)
        .map_err(|e| MonarrError::Policy(format!("invalid YouTube CDN redirect target: {e}")))?;
    validate_youtube_cdn_url(next.as_str())
}

async fn send_youtube_cdn_get_with_redirects(
    http: &reqwest::Client,
    initial: &reqwest::Url,
    user_agent: &str,
    range_hdr: Option<&str>,
    timeout: Duration,
) -> Result<reqwest::Response> {
    let mut current = initial.clone();
    for hop in 0..=MAX_YOUTUBE_CDN_REDIRECT_HOPS {
        let mut req = http
            .get(current.as_str())
            .header(reqwest::header::USER_AGENT, user_agent)
            .timeout(timeout);
        if let Some(r) = range_hdr {
            req = req.header(reqwest::header::RANGE, r);
        }
        let resp = req.send().await.map_err(|e| {
            MonarrError::Network(format!(
                "YouTube CDN request failed: {}",
                monarr_kernel::http::redact_error(&e)
            ))
        })?;
        let code = resp.status().as_u16();
        if matches!(code, 301 | 302 | 303 | 307 | 308) {
            if hop == MAX_YOUTUBE_CDN_REDIRECT_HOPS {
                return Err(MonarrError::Network(format!(
                    "YouTube CDN exceeded {MAX_YOUTUBE_CDN_REDIRECT_HOPS} redirect hops"
                )));
            }
            let loc = resp
                .headers()
                .get(reqwest::header::LOCATION)
                .and_then(|v| v.to_str().ok())
                .ok_or_else(|| {
                    MonarrError::Network(format!(
                        "YouTube CDN HTTP {code} missing valid UTF-8 Location header"
                    ))
                })?;
            current = resolve_and_validate_youtube_cdn_redirect(&current, loc)?;
            continue;
        }
        return Ok(resp);
    }
    Err(MonarrError::Network(
        "YouTube CDN redirect loop aborted".into(),
    ))
}

#[cfg(test)]
tokio::task_local! { pub(super) static TEST_CDN: reqwest::Url; }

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
    let validated_url = validate_youtube_cdn_url(url)?;
    #[cfg(test)]
    let validated_url = TEST_CDN
        .try_with(|base| base.join(validated_url.path()).unwrap())
        .unwrap_or(validated_url);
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
            // Single streamed GET when server omits contentLength, strictly capped.
            let mut resp = send_youtube_cdn_get_with_redirects(
                http,
                &validated_url,
                user_agent,
                None,
                Duration::from_secs(timeout_secs.max(60)),
            )
            .await?;
            if !resp.status().is_success() {
                return Err(MonarrError::Network(format!(
                    "stream GET returned HTTP {}",
                    resp.status()
                )));
            }
            let total_hdr = resp.content_length();
            if total_hdr.is_some_and(|l| l > MAX_STREAM_BYTES_WITHOUT_LENGTH) {
                return Err(MonarrError::Policy(format!(
                    "stream Content-Length exceeds {MAX_STREAM_BYTES_WITHOUT_LENGTH} byte cap"
                )));
            }
            while let Some(bytes) = tokio::select! {
                _ = cancel.cancelled() => return Err(MonarrError::Policy("download cancelled".into())),
                chunk = resp.chunk() => chunk.map_err(|e| MonarrError::Network(format!("stream chunk error: {}", monarr_kernel::http::redact_error(&e))))?,
            } {
                let next_total = downloaded.saturating_add(bytes.len() as u64);
                if next_total > MAX_STREAM_BYTES_WITHOUT_LENGTH {
                    return Err(MonarrError::Policy(format!(
                        "stream exceeded {MAX_STREAM_BYTES_WITHOUT_LENGTH} byte cap"
                    )));
                }
                file.write_all(&bytes).await.map_err(|e| {
                    MonarrError::Storage(format!("stream write failed: {e}"))
                })?;
                downloaded = next_total;
                on_progress(downloaded, total_hdr);
            }
            file.flush()
                .await
                .map_err(|e| MonarrError::Storage(format!("stream flush failed: {e}")))?;
            if downloaded == 0 {
                return Err(MonarrError::Network(
                    "stream GET returned empty body".into(),
                ));
            }
            if let Some(expected) = total_hdr {
                if downloaded != expected {
                    return Err(MonarrError::Network(format!(
                        "stream GET truncated: expected {expected} bytes, got {downloaded}"
                    )));
                }
            }
            return Ok(downloaded);
        };

        while downloaded < total {
            let end = (downloaded + CHUNK_SIZE_BYTES - 1).min(total - 1);
            let expected_len = end - downloaded + 1;
            let range_hdr = format!("bytes={downloaded}-{end}");
            let mut attempt = 0u32;
            loop {
                if cancel.is_cancelled() {
                    return Err(MonarrError::Policy("download cancelled".into()));
                }
                let attempt_res = async {
                    let resp = send_youtube_cdn_get_with_redirects(
                        http,
                        &validated_url,
                        user_agent,
                        Some(&range_hdr),
                        chunk_timeout,
                    )
                    .await?;
                    read_bounded_range_chunk(resp, downloaded, total, expected_len, cancel).await
                }
                .await;

                match attempt_res {
                    Ok(chunk_bytes) => {
                        if chunk_bytes.is_empty() {
                            return Err(MonarrError::Network("unexpected empty range chunk".into()));
                        }
                        if chunk_bytes.len() as u64 > expected_len {
                            return Err(MonarrError::Network(format!(
                                "range chunk exceeded requested length ({} > {expected_len})",
                                chunk_bytes.len()
                            )));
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
    if !(0..=10_000).contains(&num) {
        return None;
    }
    let now = Utc::now();
    let delta = if lower.contains("minute") {
        ChronoDuration::try_minutes(num)?
    } else if lower.contains("hour") {
        ChronoDuration::try_hours(num)?
    } else if lower.contains("day") {
        ChronoDuration::try_days(num)?
    } else if lower.contains("week") {
        ChronoDuration::try_weeks(num)?
    } else if lower.contains("month") {
        ChronoDuration::try_days(num.checked_mul(30)?)?
    } else if lower.contains("year") {
        ChronoDuration::try_days(num.checked_mul(365)?)?
    } else {
        return None;
    };
    now.checked_sub_signed(delta)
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

const VIDEO_BYLINES: [&str; 3] = ["ownerText", "longBylineText", "shortBylineText"];
const AVATAR_CHANNEL_ID: &str = "/channelThumbnailSupportedRenderers/channelThumbnailWithLinkRenderer/navigationEndpoint/browseEndpoint/browseId";

// A byline's display name is not a stable identifier. Keep the linked owner and
// its label together, even if another byline only contains display text.
fn video_byline(vr: &Value) -> (Option<&str>, Option<String>) {
    let mut name = None;
    for field in VIDEO_BYLINES {
        let Some(byline) = vr.get(field) else {
            continue;
        };
        let label = extract_text(Some(byline)).filter(|text| !text.is_empty());
        if let Some(id) = byline
            .pointer("/runs/0/navigationEndpoint/browseEndpoint/browseId")
            .and_then(Value::as_str)
        {
            return (Some(id), label.or(name));
        }
        name = name.or(label);
    }
    // Some renderers provide plain byline text and link the channel only
    // through the avatar. Never infer an owner by searching the display name.
    let owner = vr["channelId"]
        .as_str()
        .or_else(|| vr.pointer(AVATAR_CHANNEL_ID).and_then(Value::as_str));
    (owner, name)
}

fn browse_entry_from_renderer(vr: &Value, vid: &str) -> YouTubeAtomEntry {
    let title = extract_text(vr.get("title")).unwrap_or_else(|| vid.to_string());
    let thumbnail_url = normalize_yt_thumb(
        vr.get("thumbnail")
            .and_then(|t| t.get("thumbnails"))
            .and_then(Value::as_array)
            .and_then(|a| a.last())
            .and_then(|t| t.get("url"))
            .and_then(Value::as_str),
    );
    let published_at =
        extract_text(vr.get("publishedTimeText")).and_then(|s| parse_relative_published_text(&s));
    let is_short = vr
        .get("navigationEndpoint")
        .and_then(|e| e.get("reelWatchEndpoint"))
        .is_some();
    YouTubeAtomEntry {
        video_id: vid.to_string(),
        title,
        url: format!("https://www.youtube.com/watch?v={vid}"),
        published_at,
        thumbnail_url,
        description: None,
        is_short,
    }
}

fn innertube_web_context() -> Value {
    json!({
        "client": {
            "clientName": "WEB",
            "clientVersion": "2.20241120.01.00",
            "hl": "en",
            "gl": "US"
        }
    })
}

fn browse_request_body(
    client_ctx: &Value,
    continuation: Option<&str>,
    browse_id: &str,
    params: Option<&str>,
) -> Value {
    let mut body = json!({ "context": client_ctx });
    if let Some(tok) = continuation {
        body["continuation"] = Value::String(tok.to_string());
    } else {
        body["browseId"] = Value::String(browse_id.to_string());
        if let Some(p) = params {
            body["params"] = Value::String(p.to_string());
        }
    }
    body
}

async fn post_innertube_browse(
    http: &reqwest::Client,
    body: &Value,
    _base: Option<&str>,
) -> Result<Value> {
    let url = INNERTUBE_BROWSE_URL;
    #[cfg(test)]
    let url = _base.map_or_else(
        || url.to_owned(),
        |base| format!("{base}/youtubei/v1/browse"),
    );
    let resp = http
        .post(url)
        .header(reqwest::header::USER_AGENT, UA_WEB)
        .json(body)
        .send()
        .await
        .map_err(|e| {
            MonarrError::Network(format!(
                "youtube browse request failed: {}",
                monarr_kernel::http::redact_error(&e)
            ))
        })?;
    if !resp.status().is_success() {
        return Err(MonarrError::Network(format!(
            "youtube browse returned HTTP {}",
            resp.status()
        )));
    }
    monarr_kernel::http::read_bounded_json(resp, MAX_INNERTUBE_JSON_BYTES).await
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub(super) struct VerifiedChannel {
    pub title: String,
    pub subscriber_count: Option<u64>,
    pub subscriber_text: Option<String>,
}

// Both requests use en-US. Require the entire label because handles and video
// totals share these fields. Keep YouTube's rounded text for display.
fn subscribers(text: &str) -> Option<(u64, String)> {
    static LABEL: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(concat!(
            r"^(?:([0-9]{1,3}(?:\.[0-9]{1,3})?)([KMB])",
            r"|([0-9]+|[0-9]{1,3}(?:,[0-9]{3})+))\p{Zs}+subscribers?$"
        ))
        .expect("valid subscriber label")
    });
    let text = text.trim();
    let fields = LABEL.captures(text)?;
    let count = if let Some(full) = fields.get(3) {
        full.as_str().replace(',', "").parse().ok()?
    } else {
        let scale = match &fields[2] {
            "K" => 1_000.0,
            "M" => 1_000_000.0,
            "B" => 1_000_000_000.0,
            _ => return None,
        };
        (fields[1].parse::<f64>().ok()? * scale).round() as u64
    };
    Some((count, text.to_owned()))
}

/// Only a badge on the requested channel's own header identifies its publisher.
/// The caller still needs independent evidence tying that publisher to a show.
pub(super) async fn verified_channel(
    http: &reqwest::Client,
    channel_id: &str,
    base: Option<&str>,
) -> Result<Option<VerifiedChannel>> {
    Ok(verified_channel_page(http, channel_id, base)
        .await?
        .map(|(channel, _)| channel))
}

/// Keep publisher links and the verified header bound to the same response.
pub(super) async fn verified_channel_page(
    http: &reqwest::Client,
    channel_id: &str,
    base: Option<&str>,
) -> Result<Option<(VerifiedChannel, Value)>> {
    if !is_valid_channel_id(channel_id) {
        return Err(MonarrError::Parse("invalid YouTube channel ID".into()));
    }
    let body = browse_request_body(&innertube_web_context(), None, channel_id, None);
    let page = post_innertube_browse(http, &body, base).await?;
    Ok(parse_verified_channel(&page, channel_id).map(|channel| (channel, page)))
}

fn parse_verified_channel(page: &Value, channel_id: &str) -> Option<VerifiedChannel> {
    let title = parse_verified_channel_title(page, channel_id)?;
    let header = &page["header"];
    let audience = if let Some(legacy) = header.get("c4TabbedHeaderRenderer") {
        extract_text(legacy.get("subscriberCountText"))
            .as_deref()
            .and_then(subscribers)
    } else {
        header
            .pointer("/pageHeaderRenderer/content/pageHeaderViewModel/metadata/contentMetadataViewModel/metadataRows")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .filter_map(|row| row["metadataParts"].as_array())
            .flatten()
            .find_map(|part| subscribers(part["text"]["content"].as_str()?))
    };
    let (subscriber_count, subscriber_text) = audience.unzip();
    Some(VerifiedChannel {
        title: title.to_owned(),
        subscriber_count,
        subscriber_text,
    })
}

fn parse_verified_channel_title<'a>(page: &'a Value, channel_id: &str) -> Option<&'a str> {
    let metadata = &page["metadata"]["channelMetadataRenderer"];
    let title = metadata["title"].as_str()?;
    if !is_valid_channel_id(channel_id)
        || metadata["externalId"].as_str()? != channel_id
        || title.trim().is_empty()
        || title.contains(char::is_control)
    {
        return None;
    }
    let header = &page["header"];
    let verified = match (
        header.get("pageHeaderRenderer"),
        header.get("c4TabbedHeaderRenderer"),
    ) {
        (Some(current), None) => {
            if current["pageTitle"].as_str()? != title
                || current.get("channelId").is_some_and(|id| id != channel_id)
            {
                return None;
            }
            current
                .pointer(
                    "/content/pageHeaderViewModel/title/dynamicTextViewModel/text/attachmentRuns",
                )?
                .as_array()?
                .iter()
                .filter_map(|run| {
                    run.pointer("/element/type/imageType/image/sources")?
                        .as_array()
                })
                .flatten()
                .any(|source| source["clientResource"]["imageName"] == "CHECK_CIRCLE_FILLED")
        }
        (None, Some(legacy)) => {
            legacy["channelId"].as_str()? == channel_id
                && legacy["title"].as_str()? == title
                && legacy["badges"].as_array()?.iter().any(|badge| {
                    let renderer = &badge["metadataBadgeRenderer"];
                    renderer["style"] == "BADGE_STYLE_TYPE_VERIFIED"
                        && renderer.get("icon").is_none_or(|icon| {
                            matches!(
                                icon["iconType"].as_str(),
                                Some("CHECK_CIRCLE_THICK" | "CHECK_CIRCLE_FILLED")
                            )
                        })
                })
        }
        _ => return None,
    };
    verified.then_some(title)
}

#[derive(Debug, Default)]
pub(super) struct ChannelUploadsPage {
    pub(super) entries: Vec<(YouTubeAtomEntry, Option<u32>)>,
    pub(super) continuation: Option<String>,
    pub(super) title: Option<String>,
}

/// The public uploads playlist uses the channel's suffix with a UU prefix.
/// Fetch one page at a time so large channels can be queued incrementally.
pub(super) async fn fetch_channel_uploads_page(
    http: &reqwest::Client,
    channel_id: &str,
    continuation: Option<&str>,
) -> Result<ChannelUploadsPage> {
    if !is_valid_channel_id(channel_id) {
        return Err(MonarrError::Parse("invalid YouTube channel ID".into()));
    }
    let playlist_id = format!("UU{}", &channel_id[2..]);
    let body = browse_request_body(
        &innertube_web_context(),
        continuation,
        &format!("VL{playlist_id}"),
        None,
    );
    let page = post_innertube_browse(http, &body, None).await?;
    parse_channel_uploads_page(&page, channel_id, &playlist_id).map_err(|err| {
        // Never include response contents, video IDs or continuation tokens in diagnostics.
        tracing::warn!(
            first = continuation.is_none(),
            has_contents = page.get("contents").is_some(),
            has_alert = page.get("alerts").is_some(),
            "YouTube uploads response could not be read"
        );
        let note = if continuation.is_none() {
            " No videos were queued. You can still choose individual videos."
        } else {
            ""
        };
        MonarrError::Network(format!(
            "Could not read this channel’s uploads. {err}.{note}"
        ))
    })
}

// Only descend through the main browse tab. Sidebars, shelves and suggestions
// can include unrelated videos and their own continuation commands.
fn uploads_list(node: &Value) -> Option<&Value> {
    if let Some(items) = node.as_array() {
        return items.iter().find_map(uploads_list);
    }
    if node.get("selected").and_then(Value::as_bool) == Some(false) {
        return None;
    }
    node.get("playlistVideoListRenderer")
        .or_else(|| node.get("richGridRenderer"))
        .or_else(|| node.get("gridRenderer"))
        .or_else(|| {
            [
                "twoColumnBrowseResultsRenderer",
                "singleColumnBrowseResultsRenderer",
                "expandableTabRenderer",
                "playlistVideoListContinuation",
                "tabs",
                "tabRenderer",
                "content",
                "sectionListRenderer",
                "contents",
                "itemSectionRenderer",
            ]
            .iter()
            .filter_map(|field| node.get(*field))
            .find_map(uploads_list)
        })
}

// Rich grids can also contain recommendations. Only accept a video when
// its owner AND playlist navigation identify this channel's actual uploads.
fn upload_renderer(item: &Value) -> Option<(&Value, bool)> {
    let inner = item.pointer("/richItemRenderer/content").unwrap_or(item);
    if let Some(v) = inner.get("playlistVideoRenderer") {
        return Some((v, false));
    }
    inner
        .get("videoRenderer")
        .or_else(|| inner.get("gridVideoRenderer"))
        .map(|vr| (vr, true))
}

fn parse_channel_uploads_page(
    page: &Value,
    channel_id: &str,
    playlist_id: &str,
) -> Result<ChannelUploadsPage> {
    let invalid_page =
        || MonarrError::Parse("YouTube returned an unrecognized channel uploads page".into());
    if page["alerts"]
        .as_array()
        .is_some_and(|alerts| alerts.iter().any(|a| a["alertRenderer"]["type"] == "ERROR"))
    {
        return Err(MonarrError::Network(
            "YouTube says the uploads playlist is unavailable".into(),
        ));
    }
    let list = page
        .get("contents")
        .and_then(uploads_list)
        .or_else(|| page.pointer("/continuationContents/playlistVideoListContinuation"))
        .or_else(|| page.pointer("/continuationContents/richGridContinuation"))
        .or_else(|| {
            [
                "onResponseReceivedActions",
                "onResponseReceivedEndpoints",
                "onResponseReceivedCommands",
            ]
            .iter()
            .filter_map(|field| page.get(*field)?.as_array())
            .flatten()
            .filter_map(|action| {
                action
                    .get("appendContinuationItemsAction")
                    .or_else(|| action.get("reloadContinuationItemsCommand"))
            })
            .find(|action| {
                action["continuationItems"]
                    .as_array()
                    .is_some_and(|items| items.iter().any(|item| upload_renderer(item).is_some()))
            })
        })
        .ok_or_else(invalid_page)?;
    if [
        list.get("playlistId"),
        page.pointer("/header/playlistHeaderRenderer/playlistId"),
    ]
    .into_iter()
    .flatten()
    .any(|id| id.as_str() != Some(playlist_id))
    {
        return Err(MonarrError::Parse(
            "YouTube returned a different uploads playlist".into(),
        ));
    }
    let items = list
        .get("contents")
        .or_else(|| list.get("continuationItems"))
        .or_else(|| list.get("items"))
        .and_then(Value::as_array)
        .ok_or_else(invalid_page)?;
    let (owner, title) = video_byline(&page["header"]["playlistHeaderRenderer"]);
    let mut result = ChannelUploadsPage {
        title: title.filter(|_| owner.is_none_or(|id| id == channel_id)),
        ..Default::default()
    };
    // Older playlist responses carry the cursor beside the items.
    let tokens = list["continuations"]
        .as_array()
        .into_iter()
        .flatten()
        .map(|control| control.pointer("/nextContinuationData/continuation"))
        .chain(
            items
                .iter()
                .filter_map(|item| item.get("continuationItemRenderer"))
                .map(|control| control.pointer("/continuationEndpoint/continuationCommand/token")),
        );
    for value in tokens {
        let token = value
            .and_then(Value::as_str)
            .filter(|token| !token.trim().is_empty())
            .ok_or_else(invalid_page)?;
        if result
            .continuation
            .as_deref()
            .is_some_and(|prev| prev != token)
        {
            return Err(invalid_page());
        }
        result.continuation = Some(token.to_string());
    }
    let mut saw_upload = false;
    for item in items {
        let Some((vr, needs_proof)) = upload_renderer(item) else {
            continue;
        };
        if needs_proof
            && (video_byline(vr).0 != Some(channel_id)
                || vr
                    .pointer("/navigationEndpoint/watchEndpoint/playlistId")
                    .and_then(Value::as_str)
                    != Some(playlist_id))
        {
            continue;
        }
        saw_upload = true;
        let Some(vid) = vr["videoId"].as_str().filter(|id| is_valid_video_id(id)) else {
            continue;
        };
        let (owner, name) = video_byline(vr);
        let nav = &vr["navigationEndpoint"];
        let watch = &nav["watchEndpoint"];
        if owner.is_some_and(|id| id != channel_id)
            || vr["channelId"].as_str().is_some_and(|id| id != channel_id)
            || watch["playlistId"]
                .as_str()
                .is_some_and(|id| id != playlist_id)
            || watch["videoId"].as_str().is_some_and(|id| id != vid)
            || vr["isPlayable"] == false
            || vr["isPrivate"] == true
            || vr["isLive"] == true
            || vr["isUpcoming"] == true
            || vr.get("unplayableText").is_some()
            || vr.get("upcomingEventData").is_some()
        {
            continue;
        }
        let mut entry = browse_entry_from_renderer(vr, vid);
        if matches!(
            entry.title.as_str(),
            "[Private video]" | "[Deleted video]" | "[Unavailable video]"
        ) {
            continue;
        }
        let metadata = &nav["commandMetadata"]["webCommandMetadata"];
        let mut styles = vr["thumbnailOverlays"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|overlay| overlay["thumbnailOverlayTimeStatusRenderer"]["style"].as_str());
        if styles
            .clone()
            .any(|style| matches!(style, "LIVE" | "UPCOMING"))
        {
            continue;
        }
        entry.is_short |= vr["isShort"] == true
            || metadata["webPageType"] == "WEB_PAGE_TYPE_SHORTS"
            || metadata["url"]
                .as_str()
                .is_some_and(|url| url.starts_with("/shorts/"))
            || styles.any(|style| style == "SHORTS");
        if result.title.is_none() {
            result.title = name;
        }
        let duration_secs = vr["lengthSeconds"]
            .as_str()
            .and_then(|s| s.parse().ok())
            .or_else(|| {
                extract_text(vr.get("lengthText"))
                    .and_then(|s| parse_duration_text(&s))
                    .and_then(|n| u32::try_from(n).ok())
            });
        result.entries.push((entry, duration_secs));
    }
    if !saw_upload && !items.is_empty() {
        return Err(invalid_page());
    }
    Ok(result)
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
                        out.push(browse_entry_from_renderer(vr, vid));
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
            if !is_valid_playlist_id(&v) {
                return Err(MonarrError::Policy("invalid YouTube playlist ID".into()));
            }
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

    let client_ctx = innertube_web_context();

    let mut seen = HashSet::new();
    let mut requested_tokens = HashSet::new();
    let mut entries = Vec::new();
    let mut continuation: Option<String> = None;
    let mut pages = 0usize;

    loop {
        let body = browse_request_body(&client_ctx, continuation.as_deref(), &bid, params);
        let val = post_innertube_browse(http, &body, None).await?;

        let prev_len = entries.len();
        let mut next_tokens = Vec::new();
        collect_browse_videos(&val, &mut seen, &mut entries, &mut next_tokens, limit);
        pages += 1;

        if entries.len() >= limit || entries.len() == prev_len || pages >= 50 {
            break;
        }
        let Some(next) = next_tokens.into_iter().next() else {
            break;
        };
        if !requested_tokens.insert(next.clone()) {
            break;
        }
        continuation = Some(next);
    }

    Ok(entries)
}

/// Hard ceiling on entries in one playlist snapshot.
const MAX_PLAYLIST_ENTRIES: usize = 5000;
/// Browse pages carry about 100 entries, so 5,000 entries need 50 pages. The margin absorbs
/// short pages. Reaching it with a continuation left marks the snapshot incomplete.
const MAX_PLAYLIST_PAGES: usize = 60;

/// Containers that hold playlist items on the first page and on continuation pages.
const PLAYLIST_LIST_CONTAINERS: &[&str] = &[
    "playlistVideoListRenderer",
    "playlistVideoListContinuation",
    "appendContinuationItemsAction",
];

/// Video renderers that carry no playlist occurrence. Seeing one means the response shape is
/// not the one this parser understands, so the snapshot cannot be authoritative.
const NON_PLAYLIST_VIDEO_RENDERERS: &[&str] = &[
    "videoRenderer",
    "gridVideoRenderer",
    "compactVideoRenderer",
    "playlistPanelVideoRenderer",
    "reelItemRenderer",
    "richItemRenderer",
    "lockupViewModel",
];

/// Ordered playlist membership read from InnerTube browse pages.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct PlaylistSnapshot {
    /// Provider occurrence identifier (`setVideoId`) paired with its video, in provider order.
    /// A video listed twice appears twice under distinct occurrence identifiers.
    pub entries: Vec<(String, YouTubeAtomEntry)>,
    /// True only when every page was read, every item carried consistent identifiers and no
    /// cap, repeated token, provider alert or unrecognized content was met. Only a complete
    /// snapshot may tombstone membership. No snapshot ever authorizes file removal.
    pub complete: bool,
}

fn is_valid_playlist_id(s: &str) -> bool {
    (2..=64).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
}

fn is_valid_occurrence_id(s: &str) -> bool {
    (1..=128).contains(&s.len())
        && s.bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'='))
}

fn playlist_id_from_url(source_url: &str) -> Result<String> {
    let parsed = reqwest::Url::parse(source_url.trim())
        .map_err(|e| MonarrError::Parse(format!("invalid YouTube URL '{source_url}': {e}")))?;
    let mut lists = parsed
        .query_pairs()
        .filter(|(k, _)| k == "list")
        .map(|(_, v)| v.into_owned());
    let first = lists.next();
    if lists.any(|other| Some(&other) != first.as_ref()) {
        return Err(MonarrError::Parse(format!(
            "youtube_innertube: conflicting playlist ids in '{source_url}'"
        )));
    }
    match first {
        Some(id) if is_valid_playlist_id(&id) => Ok(id),
        _ => Err(MonarrError::Parse(format!(
            "youtube_innertube: no valid playlist id in '{source_url}'"
        ))),
    }
}

#[derive(Default)]
struct PlaylistPageScan<'a> {
    renderers: Vec<&'a Value>,
    tokens: Vec<String>,
    saw_list: bool,
    unknown: bool,
}

fn scan_playlist_page<'a>(node: &'a Value, scan: &mut PlaylistPageScan<'a>) {
    match node {
        Value::Object(map) => {
            for (key, value) in map {
                if key == "playlistVideoRenderer" {
                    scan.renderers.push(value);
                    continue;
                }
                if PLAYLIST_LIST_CONTAINERS.contains(&key.as_str()) {
                    scan.saw_list = true;
                }
                if NON_PLAYLIST_VIDEO_RENDERERS.contains(&key.as_str()) {
                    scan.unknown = true;
                }
                if key == "continuationCommand" {
                    if let Some(tok) = value.get("token").and_then(Value::as_str) {
                        if !tok.is_empty() && !scan.tokens.iter().any(|t| t == tok) {
                            scan.tokens.push(tok.to_string());
                        }
                    }
                }
                scan_playlist_page(value, scan);
            }
        }
        Value::Array(arr) => {
            for v in arr {
                scan_playlist_page(v, scan);
            }
        }
        _ => {}
    }
}

/// Returns `None` when an identifier is missing, malformed or contradicted inside the item.
fn parse_playlist_item(vr: &Value, playlist_id: &str) -> Option<(String, YouTubeAtomEntry)> {
    let vid = vr
        .get("videoId")
        .and_then(Value::as_str)
        .filter(|v| is_valid_video_id(v))?;
    let set_id = vr
        .get("setVideoId")
        .and_then(Value::as_str)
        .filter(|s| is_valid_occurrence_id(s))?;
    if let Some(watch) = vr
        .get("navigationEndpoint")
        .and_then(|e| e.get("watchEndpoint"))
    {
        let conflicts = |key: &str, expected: &str| {
            watch.get(key).is_some_and(|v| v.as_str() != Some(expected))
        };
        if conflicts("videoId", vid) || conflicts("playlistId", playlist_id) {
            return None;
        }
    }
    Some((set_id.to_string(), browse_entry_from_renderer(vr, vid)))
}

/// Pagination state for one playlist snapshot. Every doubt clears `authoritative`.
struct PlaylistPager {
    playlist_id: String,
    limit: usize,
    entries: Vec<(String, YouTubeAtomEntry)>,
    occurrences: HashSet<String>,
    requested_tokens: HashSet<String>,
    pages: usize,
    authoritative: bool,
}

impl PlaylistPager {
    fn new(playlist_id: &str, limit: usize) -> Self {
        Self {
            playlist_id: playlist_id.to_string(),
            limit: limit.clamp(1, MAX_PLAYLIST_ENTRIES),
            entries: Vec::new(),
            occurrences: HashSet::new(),
            requested_tokens: HashSet::new(),
            pages: 0,
            authoritative: true,
        }
    }

    fn degrade(&mut self, reason: &str) {
        if self.authoritative {
            tracing::debug!(
                playlist_id = %self.playlist_id,
                page = self.pages,
                reason,
                "youtube playlist snapshot is not authoritative"
            );
        }
        self.authoritative = false;
    }

    /// Ingests one browse response in request order and returns the continuation to request
    /// next. `None` ends the snapshot.
    fn ingest(&mut self, page: &Value) -> Option<String> {
        self.pages += 1;
        if page
            .get("alerts")
            .and_then(Value::as_array)
            .is_some_and(|a| !a.is_empty())
        {
            self.degrade("provider alert, entries may be hidden");
        }
        let mut scan = PlaylistPageScan::default();
        scan_playlist_page(page, &mut scan);
        if !scan.saw_list {
            self.degrade("no playlist list container");
        }
        if scan.unknown {
            self.degrade("unrecognized video renderer");
        }

        let mut added = 0usize;
        for vr in scan.renderers {
            let Some((set_id, entry)) = parse_playlist_item(vr, &self.playlist_id) else {
                self.degrade("missing or conflicting identifiers");
                continue;
            };
            if self.occurrences.contains(&set_id) {
                self.degrade("repeated occurrence id");
                continue;
            }
            if self.entries.len() >= self.limit {
                self.degrade("entry cap reached");
                break;
            }
            self.occurrences.insert(set_id.clone());
            self.entries.push((set_id, entry));
            added += 1;
        }
        if added == 0 {
            self.degrade("page added no entries");
            return None;
        }

        if scan.tokens.len() > 1 {
            self.degrade("ambiguous continuation");
        }
        let next = scan.tokens.into_iter().next()?;
        if self.entries.len() >= self.limit {
            self.degrade("entry cap reached");
            return None;
        }
        if !self.requested_tokens.insert(next.clone()) {
            self.degrade("repeated continuation token");
            return None;
        }
        if self.pages >= MAX_PLAYLIST_PAGES {
            self.degrade("page cap reached");
            return None;
        }
        Some(next)
    }

    fn finish(self) -> PlaylistSnapshot {
        PlaylistSnapshot {
            complete: self.authoritative && !self.entries.is_empty(),
            entries: self.entries,
        }
    }
}

/// Drives the pager. A failed first page is an error. A later failure keeps the entries read so
/// far and marks the snapshot incomplete so unseen entries stay untouched.
async fn collect_playlist_snapshot<F, Fut>(
    playlist_id: &str,
    limit: usize,
    mut fetch_page: F,
) -> Result<PlaylistSnapshot>
where
    F: FnMut(Option<String>) -> Fut,
    Fut: std::future::Future<Output = Result<Value>>,
{
    let mut pager = PlaylistPager::new(playlist_id, limit);
    let mut continuation: Option<String> = None;
    loop {
        let page = match fetch_page(continuation.take()).await {
            Ok(page) => page,
            Err(e) if pager.pages == 0 => return Err(e),
            Err(e) => {
                tracing::warn!(
                    %playlist_id,
                    error = %e,
                    "youtube playlist page failed, keeping partial snapshot"
                );
                pager.degrade("page request failed");
                break;
            }
        };
        match pager.ingest(&page) {
            Some(next) => continuation = Some(next),
            None => break,
        }
    }
    Ok(pager.finish())
}

/// Fetch ordered playlist membership via InnerTube `/youtubei/v1/browse`.
///
/// Unlike [`fetch_channel_videos_innertube`] this keeps every occurrence in provider order,
/// keyed by `setVideoId`, so a video listed twice appears twice. See [`PlaylistSnapshot`] for
/// when the result is authoritative.
pub async fn fetch_playlist_snapshot_innertube(
    http: &reqwest::Client,
    source_url: &str,
    limit: usize,
) -> Result<PlaylistSnapshot> {
    let playlist_id = playlist_id_from_url(source_url)?;
    let browse_id = format!("VL{playlist_id}");
    let client_ctx = innertube_web_context();
    collect_playlist_snapshot(&playlist_id, limit, |token: Option<String>| {
        let body = browse_request_body(&client_ctx, token.as_deref(), &browse_id, None);
        async move { post_innertube_browse(http, &body, None).await }
    })
    .await
}

/// Resolve `@handle` / `/c/...` / channel URL into `(channel_id, optional_title)` via InnerTube.
pub async fn resolve_channel_innertube(
    http: &reqwest::Client,
    url: &str,
) -> Result<Option<(String, Option<String>)>> {
    resolve_channel_innertube_at(http, url, None).await
}

pub(super) async fn resolve_channel_innertube_at(
    http: &reqwest::Client,
    url: &str,
    _base: Option<&str>,
) -> Result<Option<(String, Option<String>)>> {
    let endpoint = INNERTUBE_RESOLVE_URL;
    #[cfg(test)]
    let endpoint = _base.map_or_else(
        || endpoint.to_owned(),
        |base| format!("{base}/youtubei/v1/navigation/resolve_url"),
    );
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
        .post(endpoint)
        .header(reqwest::header::USER_AGENT, UA_WEB)
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            MonarrError::Network(format!(
                "youtube resolve_url failed: {}",
                monarr_kernel::http::redact_error(&e)
            ))
        })?;
    if !resp.status().is_success() {
        return Ok(None);
    }
    let val: Value = monarr_kernel::http::read_bounded_json(resp, MAX_INNERTUBE_JSON_BYTES)
        .await
        .unwrap_or(Value::Null);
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

// A renderer may link multiple channels, e.g. when collaborators are listed.
// Only offer the video if every available owner ID agrees.
fn search_owner_allowed(vr: &Value, owner: Option<&str>, allowed: &[String]) -> bool {
    let Some(id) = owner.filter(|id| is_valid_channel_id(id)) else {
        return false;
    };
    let bylines = VIDEO_BYLINES
        .into_iter()
        .filter_map(|field| vr[field]["runs"].as_array())
        .flatten()
        .filter_map(|run| run.pointer("/navigationEndpoint/browseEndpoint/browseId"));
    allowed.iter().any(|channel| channel == id)
        && [vr.get("channelId"), vr.pointer(AVATAR_CHANNEL_ID)]
            .into_iter()
            .flatten()
            .chain(bylines)
            .all(|hint| hint.as_str() == Some(id))
}

fn collect_search_videos(
    node: &Value,
    seen: &mut HashSet<String>,
    out: &mut Vec<Value>,
    limit: usize,
    allowed_channels: Option<&[String]>,
) {
    if out.len() >= limit {
        return;
    }
    match node {
        Value::Object(map) => {
            if let Some(vr) = map.get("videoRenderer") {
                if let Some(vid) = vr.get("videoId").and_then(Value::as_str) {
                    let (owner_id, channel) = video_byline(vr);
                    if is_valid_video_id(vid)
                        && allowed_channels
                            .is_none_or(|ids| search_owner_allowed(vr, owner_id, ids))
                        && seen.insert(vid.to_string())
                    {
                        let title =
                            extract_text(vr.get("title")).unwrap_or_else(|| vid.to_string());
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
                            .and_then(Value::as_str);
                        let thumbnail_url = normalize_yt_thumb(raw_thumb).unwrap_or_else(|| {
                            format!("https://i.ytimg.com/vi/{vid}/hqdefault.jpg")
                        });
                        let webpage_url = format!("https://www.youtube.com/watch?v={vid}");
                        out.push(json!({
                            "video_id": vid,
                            "title": title,
                            "channel": channel.unwrap_or_default(),
                            "channel_id": owner_id.filter(|id| is_valid_channel_id(id)),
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
                collect_search_videos(v, seen, out, limit, allowed_channels);
                if out.len() >= limit {
                    return;
                }
            }
        }
        Value::Array(arr) => {
            for v in arr {
                collect_search_videos(v, seen, out, limit, allowed_channels);
                if out.len() >= limit {
                    return;
                }
            }
        }
        _ => {}
    }
}

/// Parse raw InnerTube search metadata without authorizing any videos for download.
pub fn parse_innertube_search_response(val: &Value, limit: usize) -> Vec<Value> {
    parse_search_videos(val, limit, None)
}

fn parse_search_videos(
    val: &Value,
    limit: usize,
    allowed_channels: Option<&[String]>,
) -> Vec<Value> {
    let limit = limit.clamp(1, 10);
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(limit);
    collect_search_videos(val, &mut seen, &mut out, limit, allowed_channels);
    out
}

/// Search InnerTube for videos owned by one of the supplied channels.
pub async fn search_videos_innertube(
    http: &reqwest::Client,
    query: &str,
    limit: usize,
    allowed_channels: &[String],
) -> Result<Vec<Value>> {
    search_videos_innertube_at(http, query, limit, allowed_channels, None).await
}

pub(super) async fn search_videos_innertube_at(
    http: &reqwest::Client,
    query: &str,
    limit: usize,
    allowed_channels: &[String],
    _base: Option<&str>,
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
    if !allowed_channels.iter().any(|id| is_valid_channel_id(id)) {
        return Ok(Vec::new());
    }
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

    let url = INNERTUBE_SEARCH_URL;
    #[cfg(test)]
    let url = _base.map_or_else(
        || url.to_owned(),
        |base| format!("{base}/youtubei/v1/search"),
    );
    let resp = http
        .post(url)
        .header(reqwest::header::USER_AGENT, UA_WEB)
        .timeout(Duration::from_secs(20))
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            MonarrError::Network(format!(
                "youtube search request failed: {}",
                monarr_kernel::http::redact_error(&e)
            ))
        })?;
    if !resp.status().is_success() {
        return Err(MonarrError::Network(format!(
            "youtube search returned HTTP {}",
            resp.status()
        )));
    }

    // Search responses with long descriptions can exceed 4 MiB. Never
    // silently truncate a response and treat it as malformed JSON.
    let val: Value = monarr_kernel::http::read_bounded_json(resp, MAX_INNERTUBE_JSON_BYTES).await?;
    Ok(parse_search_videos(&val, limit, Some(allowed_channels)))
}

fn normalize_yt_thumb(raw: Option<&str>) -> Option<String> {
    let u = raw.map(str::trim).filter(|s| !s.is_empty())?;
    if u.chars().any(char::is_control) {
        return None;
    }
    let candidate = if u.starts_with("//") {
        format!("https:{u}")
    } else if u.starts_with("http://") {
        u.replacen("http://", "https://", 1)
    } else if u.starts_with("https://") {
        u.to_string()
    } else {
        return None;
    };
    let parsed = reqwest::Url::parse(&candidate).ok()?;
    if parsed.scheme() != "https"
        || parsed.host_str().is_none()
        || !parsed.username().is_empty()
        || parsed.password().is_some()
    {
        return None;
    }
    Some(parsed.to_string())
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
                    let browse_id = cr.pointer("/navigationEndpoint/browseEndpoint/browseId");
                    if is_valid_channel_id(cid)
                        && browse_id.is_none_or(|id| id.as_str() == Some(cid))
                        && seen.insert(cid.to_string())
                    {
                        let title =
                            extract_text(cr.get("title")).unwrap_or_else(|| cid.to_string());
                        // Newer cards put the handle in subscriberCountText and
                        // the subscriber count in videoCountText.
                        let label = extract_text(cr.get("subscriberCountText"));
                        let (subscriber_count, subscriber_text) = label
                            .as_deref()
                            .and_then(subscribers)
                            .or_else(|| {
                                extract_text(cr.get("videoCountText"))
                                    .as_deref()
                                    .and_then(subscribers)
                            })
                            .unzip();
                        let handle = cr
                            .pointer("/navigationEndpoint/browseEndpoint/canonicalBaseUrl")
                            .and_then(Value::as_str)
                            .map(|s| s.trim_start_matches('/'))
                            .filter(|s| s.starts_with('@'))
                            .or(label.as_deref().filter(|s| s.starts_with('@')));
                        let subtitle = match (handle, subscriber_text.as_deref()) {
                            (Some(h), Some(s)) => format!("{h} · {s}"),
                            (Some(h), None) => h.to_owned(),
                            (None, Some(s)) => s.to_owned(),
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
                            "subscriber_count": subscriber_count,
                            "subscriber_text": subscriber_text,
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

/// Collect unique channel cards. A matching video alone never qualifies its uploader.
pub fn parse_innertube_channel_search_response(val: &Value, limit: usize) -> Vec<Value> {
    let limit = limit.clamp(1, 10);
    let mut seen = HashSet::new();
    let mut out = Vec::with_capacity(limit);
    collect_search_channels(val, &mut seen, &mut out, limit);
    out
}

/// Search YouTube channels via pure-Rust InnerTube `/youtubei/v1/search`.
pub async fn search_channels_innertube(
    http: &reqwest::Client,
    query: &str,
    limit: usize,
) -> Result<Vec<Value>> {
    search_channels_innertube_at(http, query, limit, None).await
}

pub(super) async fn search_channels_innertube_at(
    http: &reqwest::Client,
    query: &str,
    limit: usize,
    _base: Option<&str>,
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
        // InnerTube search filter for result type Channel. Still check each renderer.
        "params": "EgIQAg%3D%3D",
    });

    let url = INNERTUBE_SEARCH_URL;
    #[cfg(test)]
    let url = _base.map_or_else(
        || url.to_owned(),
        |base| format!("{base}/youtubei/v1/search"),
    );
    let resp = http
        .post(url)
        .header(reqwest::header::USER_AGENT, UA_WEB)
        .timeout(Duration::from_secs(8))
        .json(&body)
        .send()
        .await
        .map_err(|e| {
            MonarrError::Network(format!(
                "youtube channel search failed: {}",
                monarr_kernel::http::redact_error(&e)
            ))
        })?;
    if !resp.status().is_success() {
        return Err(MonarrError::Network(format!(
            "youtube channel search returned HTTP {}",
            resp.status()
        )));
    }

    // Search responses with long descriptions can exceed 4 MiB. Never
    // silently truncate a response and treat it as malformed JSON.
    let val: Value = monarr_kernel::http::read_bounded_json(resp, MAX_INNERTUBE_JSON_BYTES).await?;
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
        let embed = "https://www.youtube-nocookie.com/embed/jNQXAC9IVRw?start=4";
        assert!(is_youtube_url(embed));
        assert_eq!(extract_video_id(embed).as_deref(), Some("jNQXAC9IVRw"));
        let unrelated = "https://www.youtube-nocookie.com.example/embed/jNQXAC9IVRw";
        assert!(!is_youtube_url(unrelated));
        assert!(extract_video_id(unrelated).is_none());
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
                    "itag": 18, "url": "https://rr1---sn.googlevideo.com/18",
                    "mimeType": "video/mp4; codecs=\"avc1.42001E, mp4a.40.2\"",
                    "width": 640, "height": 360, "bitrate": 500000
                }],
                "adaptiveFormats": [
                    {
                        "itag": 137, "url": "https://rr1---sn.googlevideo.com/137",
                        "mimeType": "video/mp4; codecs=\"avc1.640028\"",
                        "width": 1920, "height": 1080, "fps": 30, "bitrate": 4000000, "contentLength": "50000000"
                    },
                    {
                        "itag": 136, "url": "https://rr1---sn.googlevideo.com/136",
                        "mimeType": "video/mp4; codecs=\"avc1.4d401f\"",
                        "width": 1280, "height": 720, "fps": 25, "bitrate": 1800000, "contentLength": "26455880"
                    },
                    {
                        "itag": 247, "url": "https://rr1---sn.googlevideo.com/247",
                        "mimeType": "video/webm; codecs=\"vp9\"",
                        "width": 1280, "height": 720, "fps": 25, "bitrate": 1400000
                    },
                    {
                        "itag": 140, "url": "https://rr1---sn.googlevideo.com/140",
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
        let pick = |raw: &str, audio| FormatSelector::parse(raw).unwrap().select(&meta, audio);
        for (raw, expected) in [
            ("bestvideo[height<=720][vcodec^=avc1]+bestaudio[ext=m4a]/best[height<=720][ext=mp4]/best", 136),
            ("bv[width>=1280][fps>25][ext=mp4] + ba[acodec=mp4a.40.2] / b", 137),
            ("bv[filesize<30000000][height!=1080]+140", 136),
            ("999+140/136+140/18", 136),
            ("137+ba[acodec^=mp4a]", 137),
        ] {
            assert!(matches!(pick(raw,false).unwrap(), SelectedStreams::SeparateAv { video, audio, .. } if video.itag == expected && audio.itag == 140), "{raw}");
        }
        for raw in [
            "136+999/18",
            "bv[height<360]+ba/b[ext=mp4]",
            "best[height=360]",
        ] {
            assert!(
                matches!(pick(raw,false).unwrap(), SelectedStreams::Progressive { stream, .. } if stream.itag == 18),
                "{raw}"
            );
        }
        assert!(
            matches!(pick("bestaudio[ext=m4a]/best",true).unwrap(), SelectedStreams::AudioOnly { audio, .. } if audio.itag == 140)
        );
        // A matching WebM stream, uncertain ranking, or an unavailable filter
        // with no alternative must not silently choose an unrelated MP4.
        for raw in [
            "247+140/18",
            "bv[ext=webm]+ba/18",
            "bv+ba/b",
            "best[fps<=30]",
            "best[height<360]",
        ] {
            assert!(pick(raw, false).is_err(), "{raw}");
        }
    }

    #[test]
    fn explicit_itags_are_exact_and_ambiguous_tracks_defer_to_external() {
        let payload = json!({
            "playabilityStatus": { "status": "OK" },
            "streamingData": {
                "formats": [
                    {"itag": 18, "url": "https://rr1---sn.googlevideo.com/18", "mimeType": "video/mp4; codecs=\"avc1.42, mp4a.40.2\""}
                ],
                "adaptiveFormats": [
                    {"itag": 137, "url": "https://rr1---sn.googlevideo.com/137", "mimeType": "video/mp4; codecs=\"avc1.64\"", "height": 1080},
                    {"itag": 136, "url": "https://rr1---sn.googlevideo.com/136", "mimeType": "video/mp4; codecs=\"avc1.4d\"", "height": 720},
                    {"itag": 247, "url": "https://rr1---sn.googlevideo.com/247", "mimeType": "video/webm; codecs=\"vp9\""},
                    {"itag": 140, "url": "https://rr1---sn.googlevideo.com/140", "mimeType": "audio/mp4; CODECS = mp4a.40.2"},
                    {"itag": 4294967436_u64, "url": "https://rr1---sn.googlevideo.com/overflow", "mimeType": "audio/mp4; codecs=\"mp4a.40.2\""}
                ]
            }
        });
        let mut meta = parse_innertube_player_response("dQw4w9WgXcQ", UA_IOS, &payload).unwrap();
        let pair = FormatSelector::parse("136 + 140").unwrap();
        assert!(matches!(pair.select(&meta, false).unwrap(),
            SelectedStreams::SeparateAv { video, audio, .. } if video.itag == 136 && audio.itag == 140));
        assert!(
            matches!(FormatSelector::parse("18").unwrap().select(&meta, false).unwrap(),
            SelectedStreams::Progressive { stream, .. } if stream.itag == 18)
        );
        assert!(
            matches!(FormatSelector::parse("140").unwrap().select(&meta, true).unwrap(),
            SelectedStreams::AudioOnly { audio, .. } if audio.itag == 140)
        );
        for raw in [
            "bestvideo*+bestaudio*",
            "136+140//18",
            "0",
            "140+140",
            "137+140+18",
            "4294967436",
        ] {
            assert!(FormatSelector::parse(raw).is_none(), "{raw}");
        }
        for raw in ["247+140", "137+999", "140+137", "18+140", "137"] {
            assert!(
                FormatSelector::parse(raw)
                    .unwrap()
                    .select(&meta, false)
                    .is_err(),
                "{raw}"
            );
        }
        assert!(pair.select(&meta, true).is_err());
        let dubbed = meta.adaptive_formats.last().unwrap().clone();
        meta.adaptive_formats.push(dubbed);
        assert!(pair.select(&meta, false).is_err());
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

    const V1: &str = "aaaaaaaaaa1";
    const V2: &str = "bbbbbbbbbb2";
    const V3: &str = "cccccccccc3";

    fn playlist_item(set_id: &str, vid: &str) -> Value {
        json!({ "playlistVideoRenderer": {
            "videoId": vid,
            "setVideoId": set_id,
            "title": { "runs": [{ "text": format!("Video {vid}") }] },
            "navigationEndpoint": { "watchEndpoint": { "videoId": vid, "playlistId": "PLtest" } }
        }})
    }

    fn continuation_item(token: &str) -> Value {
        json!({ "continuationItemRenderer": {
            "continuationEndpoint": { "continuationCommand": { "token": token } }
        }})
    }

    fn first_playlist_page(items: Vec<Value>) -> Value {
        json!({ "contents": { "twoColumnBrowseResultsRenderer": { "tabs": [{ "tabRenderer": {
            "content": { "sectionListRenderer": { "contents": [{ "itemSectionRenderer": {
                "contents": [{ "playlistVideoListRenderer": { "contents": items } }]
            }}]}}
        }}]}}})
    }

    fn next_playlist_page(items: Vec<Value>) -> Value {
        json!({ "onResponseReceivedActions": [{
            "appendContinuationItemsAction": { "continuationItems": items }
        }]})
    }

    const CHANNEL_ID: &str = "UC5PYHgAzJ1wLEidB58SK6Xw";
    const UPLOADS_ID: &str = "UU5PYHgAzJ1wLEidB58SK6Xw";

    fn owner_byline(id: &str) -> Value {
        json!({ "runs": [{
            "text": "Sample channel",
            "navigationEndpoint": { "browseEndpoint": { "browseId": id } }
        }] })
    }

    #[test]
    fn video_owner_search_handles_name_only_bylines_without_guessing() {
        let byline = json!({"simpleText": "Same display name"});
        let payload = json!([
            {"videoRenderer": {"videoId": V1, "ownerText": byline, "channelId": CHANNEL_ID}},
            {"videoRenderer": {"videoId": V2, "shortBylineText": byline,
                "channelThumbnailSupportedRenderers": {"channelThumbnailWithLinkRenderer": {
                    "navigationEndpoint": {"browseEndpoint": {"browseId": CHANNEL_ID}}
                }}
            }},
            {"videoRenderer": {"videoId": V3, "ownerText": byline}}
        ]);
        let rows = parse_innertube_search_response(&payload, 3);
        assert_eq!(rows[0]["channel_id"], CHANNEL_ID);
        assert_eq!(rows[1]["channel_id"], CHANNEL_ID);
        assert_eq!(rows[1]["channel"], "Same display name");
        assert!(rows[2]["channel_id"].is_null());
    }

    #[test]
    fn wanted_search_filters_owners_before_deduplication_and_limit() {
        let other = "UC5PYHgAzJ1wLEidB58SK6XW";
        let payload = json!([
            {"videoRenderer": {"videoId": V1, "ownerText": owner_byline(other)}},
            {"videoRenderer": {"videoId": V2, "ownerText": {"simpleText": "Sample channel"}}},
            {"videoRenderer": {"videoId": V2, "ownerText": owner_byline("UCinvalid")}},
            {"videoRenderer": {"videoId": V2, "ownerText": owner_byline(CHANNEL_ID),
                "channelId": other}},
            {"videoRenderer": {"videoId": V2, "ownerText": owner_byline(CHANNEL_ID),
                "shortBylineText": owner_byline(other)}},
            {"videoRenderer": {"videoId": V2, "ownerText": owner_byline(CHANNEL_ID),
                "channelThumbnailSupportedRenderers": {"channelThumbnailWithLinkRenderer": {
                    "navigationEndpoint": {"browseEndpoint": {"browseId": other}}
                }}
            }},
            {"videoRenderer": {"videoId": V3, "ownerText": owner_byline(other)}},
            {"videoRenderer": {"videoId": V3, "ownerText": owner_byline(CHANNEL_ID)}}
        ]);
        let channels = [CHANNEL_ID.to_owned(), "UCinvalid".to_owned()];
        let rows = parse_search_videos(&payload, 1, Some(&channels));
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["video_id"], V3);
        assert_eq!(rows[0]["channel_id"], CHANNEL_ID);
        assert!(parse_search_videos(&payload, 5, Some(&[])).is_empty());
    }

    #[test]
    fn video_owner_requires_matching_video_and_unambiguous_channel_without_streams() {
        let mut payload = json!({"videoDetails": {
            "videoId": V1, "channelId": CHANNEL_ID, "author": "Sample channel"
        }});
        let expected = (CHANNEL_ID.to_string(), "Sample channel".to_string());
        assert_eq!(parse_video_owner(V1, &payload).unwrap(), expected);
        assert!(parse_video_owner(V2, &payload).is_err());
        payload["videoDetails"]["author"] = json!(" ");
        assert_eq!(parse_video_owner(V1, &payload).unwrap().1, CHANNEL_ID);
        payload["videoDetails"]["channelId"] = json!("UCinvalid");
        assert!(parse_video_owner(V1, &payload).is_err());
        payload["microformat"] = json!({"playerMicroformatRenderer": {
            "externalChannelId": CHANNEL_ID, "ownerChannelName": "Sample channel"
        }});
        payload["videoDetails"]["channelId"] = json!("UCuAXFkgsw1L7xaCfnd5JJOw");
        assert!(parse_video_owner(V1, &payload).is_err());
        payload["videoDetails"]["channelId"] = Value::Null;
        assert_eq!(parse_video_owner(V1, &payload).unwrap(), expected);
        payload["videoDetails"]["videoId"] = Value::Null;
        assert!(parse_video_owner(V1, &payload).is_err());
    }

    #[test]
    fn video_search_exposes_valid_owner_ids_without_creating_channel_results() {
        let payload = json!([
            {"videoRenderer": {"videoId": V1, "ownerText": owner_byline(CHANNEL_ID)}},
            {"videoRenderer": {"videoId": V2, "shortBylineText": owner_byline("UCinvalid")}},
            {"videoRenderer": {"videoId": V3, "longBylineText": owner_byline(CHANNEL_ID)}}
        ]);
        let rows = parse_innertube_search_response(&payload, 5);
        assert_eq!(rows[0]["channel_id"], CHANNEL_ID);
        assert!(rows[1]["channel_id"].is_null());
        assert_eq!(rows[1]["channel"], "Sample channel");
        assert_eq!(rows[2]["channel_id"], CHANNEL_ID);
        assert!(parse_innertube_channel_search_response(&payload, 5).is_empty());
    }

    #[test]
    fn channel_uploads_page_scopes_entries_and_continuations_to_the_uploads_list() {
        // Uploads have no setVideoId requirement, unlike playlist membership snapshots.
        let mut first = first_playlist_page(vec![
            json!({"playlistVideoRenderer": {
                "videoId": V1, "shortBylineText": owner_byline(CHANNEL_ID),
                "title": {"simpleText": "First upload"}, "lengthSeconds": "158",
                "navigationEndpoint": {"watchEndpoint": {"playlistId": UPLOADS_ID, "videoId": V1}}
            }}),
            json!({"playlistVideoRenderer": {
                "videoId": V2, "shortBylineText": owner_byline("UCuAXFkgsw1L7xaCfnd5JJOw")
            }}),
            playlist_item("foreign", V3),
            json!({"playlistVideoRenderer": {"videoId": V2, "isPlayable": false}}),
            json!({"playlistVideoRenderer": {
                "videoId": V3, "title": {"simpleText": "[Private video]"}
            }}),
            continuation_item("next-uploads"),
        ]);
        first["sidebar"] = json!({"playlistVideoListRenderer": {"contents": [
            {"playlistVideoRenderer": {"videoId": V3}}, continuation_item("recommendations")
        ]}});
        let page = parse_channel_uploads_page(&first, CHANNEL_ID, UPLOADS_ID).unwrap();
        assert_eq!(page.title.as_deref(), Some("Sample channel"));
        assert_eq!(page.entries.len(), 1);
        let (first, duration) = &page.entries[0];
        assert_eq!(first.video_id, V1);
        assert_eq!(first.title, "First upload");
        assert_eq!(*duration, Some(158));
        assert!(!first.is_short);
        assert_eq!(page.continuation.as_deref(), Some("next-uploads"));

        let second = next_playlist_page(vec![
            json!({"playlistVideoRenderer": {
                "videoId": V2,
                "thumbnailOverlays": [{"thumbnailOverlayTimeStatusRenderer": {"style": "SHORTS"}}]
            }}),
            json!({"playlistVideoRenderer": {
                "videoId": V3, "navigationEndpoint": {"commandMetadata": {
                    "webCommandMetadata": {"url": "/shorts/cccccccccc3"}
                }}
            }}),
        ]);
        let page = parse_channel_uploads_page(&second, CHANNEL_ID, UPLOADS_ID).unwrap();
        assert_eq!(page.entries.len(), 2);
        assert!(page.entries.iter().all(|(entry, _)| entry.is_short));
        assert!(page.continuation.is_none());
    }

    #[test]
    fn channel_uploads_page_accepts_scoped_rich_entries_and_rejects_suggestions() {
        let upload = json!({"richItemRenderer":{"content":{"videoRenderer":{
            "videoId":V1,"channelId":CHANNEL_ID,
            "navigationEndpoint":{"watchEndpoint":{"playlistId":UPLOADS_ID,"videoId":V1}}
        }}}});
        let page = json!({"contents":{"singleColumnBrowseResultsRenderer":{"tabs":[{"tabRenderer":{
            "selected":true,"content":{"richGridRenderer":{"contents":[upload,
            {"richItemRenderer":{"content":{"videoRenderer":{"videoId":V2}}}},continuation_item("next")]}}}
        }]}}});
        let found = parse_channel_uploads_page(&page, CHANNEL_ID, UPLOADS_ID).unwrap();
        assert_eq!(found.entries.len(), 1);
        assert_eq!(found.entries[0].0.video_id, V1);
        assert_eq!(found.continuation.as_deref(), Some("next"));
        let unavailable = json!({"alerts":[{"alertRenderer":{"type":"ERROR"}}]});
        assert!(parse_channel_uploads_page(&unavailable, CHANNEL_ID, UPLOADS_ID).is_err());
    }

    #[test]
    fn channel_uploads_page_rejects_unknown_shapes_and_ambiguous_paging() {
        let upload = json!({"playlistVideoRenderer": {"videoId": V1}});
        for page in [
            json!({"items": [upload]}),
            first_playlist_page(vec![json!({"videoRenderer": {"videoId": V1}})]),
            next_playlist_page(vec![upload, continuation_item("A"), continuation_item("B")]),
        ] {
            assert!(parse_channel_uploads_page(&page, CHANNEL_ID, UPLOADS_ID).is_err());
        }
    }

    /// Serves pages by continuation token. An unlisted token is an injected page failure.
    async fn snapshot_from_pages(
        limit: usize,
        pages: &[(Option<&str>, Value)],
    ) -> (Result<PlaylistSnapshot>, Vec<Option<String>>) {
        let mut requested = Vec::new();
        let result = collect_playlist_snapshot("PLtest", limit, |token: Option<String>| {
            requested.push(token.clone());
            let page = pages
                .iter()
                .find(|(t, _)| *t == token.as_deref())
                .map(|(_, page)| page.clone())
                .ok_or_else(|| MonarrError::Network("injected page failure".into()));
            async move { page }
        })
        .await;
        (result, requested)
    }

    fn occurrences(snapshot: &PlaylistSnapshot) -> Vec<(&str, &str)> {
        snapshot
            .entries
            .iter()
            .map(|(set_id, e)| (set_id.as_str(), e.video_id.as_str()))
            .collect()
    }

    #[tokio::test]
    async fn playlist_snapshot_keeps_ordered_duplicate_occurrences_across_pages() {
        let pages = [
            (
                None,
                first_playlist_page(vec![
                    playlist_item("S1", V1),
                    playlist_item("S2", V2),
                    playlist_item("S3", V1),
                    continuation_item("T1"),
                ]),
            ),
            (
                Some("T1"),
                next_playlist_page(vec![playlist_item("S4", V3), playlist_item("S5", V2)]),
            ),
        ];
        let (result, requested) = snapshot_from_pages(100, &pages).await;
        let snapshot = result.expect("snapshot");
        assert_eq!(requested, vec![None, Some("T1".to_string())]);
        assert_eq!(
            occurrences(&snapshot),
            vec![("S1", V1), ("S2", V2), ("S3", V1), ("S4", V3), ("S5", V2)]
        );
        assert_eq!(snapshot.entries[2].1.title, format!("Video {V1}"));
        assert!(snapshot.complete);
    }

    #[tokio::test]
    async fn playlist_snapshot_repeated_token_stops_and_is_incomplete() {
        let pages = [
            (
                None,
                first_playlist_page(vec![playlist_item("S1", V1), continuation_item("T1")]),
            ),
            (
                Some("T1"),
                next_playlist_page(vec![playlist_item("S2", V2), continuation_item("T1")]),
            ),
        ];
        let (result, requested) = snapshot_from_pages(100, &pages).await;
        let snapshot = result.expect("snapshot");
        assert_eq!(requested, vec![None, Some("T1".to_string())]);
        assert_eq!(occurrences(&snapshot), vec![("S1", V1), ("S2", V2)]);
        assert!(!snapshot.complete);
    }

    #[tokio::test]
    async fn playlist_snapshot_cap_is_complete_only_when_nothing_remains() {
        let exact = [(
            None,
            first_playlist_page(vec![playlist_item("S1", V1), playlist_item("S2", V2)]),
        )];
        let (result, _) = snapshot_from_pages(2, &exact).await;
        assert!(result.expect("snapshot").complete);

        let truncated_in_page = [(
            None,
            first_playlist_page(vec![
                playlist_item("S1", V1),
                playlist_item("S2", V2),
                playlist_item("S3", V3),
            ]),
        )];
        let (result, _) = snapshot_from_pages(2, &truncated_in_page).await;
        let snapshot = result.expect("snapshot");
        assert_eq!(occurrences(&snapshot), vec![("S1", V1), ("S2", V2)]);
        assert!(!snapshot.complete);

        let more_pages = [(
            None,
            first_playlist_page(vec![
                playlist_item("S1", V1),
                playlist_item("S2", V2),
                continuation_item("T1"),
            ]),
        )];
        let (result, requested) = snapshot_from_pages(2, &more_pages).await;
        assert_eq!(requested, vec![None]);
        assert!(!result.expect("snapshot").complete);
    }

    #[tokio::test]
    async fn playlist_snapshot_failed_page_keeps_partial_and_first_failure_errors() {
        let pages = [(
            None,
            first_playlist_page(vec![playlist_item("S1", V1), continuation_item("T1")]),
        )];
        let (result, requested) = snapshot_from_pages(100, &pages).await;
        let snapshot = result.expect("partial snapshot");
        assert_eq!(requested, vec![None, Some("T1".to_string())]);
        assert_eq!(occurrences(&snapshot), vec![("S1", V1)]);
        assert!(!snapshot.complete);

        let (result, _) = snapshot_from_pages(100, &[]).await;
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn playlist_snapshot_fails_closed_on_bad_identifiers_and_unknown_shapes() {
        let mut missing_set_id = playlist_item("S2", V2);
        missing_set_id["playlistVideoRenderer"]
            .as_object_mut()
            .unwrap()
            .remove("setVideoId");
        let mut wrong_watch_video = playlist_item("S3", V3);
        wrong_watch_video["playlistVideoRenderer"]["navigationEndpoint"]["watchEndpoint"]
            ["videoId"] = json!(V1);
        let mut wrong_playlist = playlist_item("S4", V3);
        wrong_playlist["playlistVideoRenderer"]["navigationEndpoint"]["watchEndpoint"]
            ["playlistId"] = json!("PLother");

        let cases = [
            ("missing setVideoId", missing_set_id),
            ("conflicting watch video", wrong_watch_video),
            ("foreign playlist", wrong_playlist),
            (
                "occurrence reused for another video",
                playlist_item("S1", V2),
            ),
            (
                "unknown renderer",
                json!({ "videoRenderer": { "videoId": V3 } }),
            ),
        ];
        for (label, extra) in cases {
            let pages = [(
                None,
                first_playlist_page(vec![playlist_item("S1", V1), extra]),
            )];
            let (result, _) = snapshot_from_pages(100, &pages).await;
            let snapshot = result.expect(label);
            assert_eq!(occurrences(&snapshot), vec![("S1", V1)], "{label}");
            assert!(!snapshot.complete, "{label}");
        }

        let mut alerted = first_playlist_page(vec![playlist_item("S1", V1)]);
        alerted["alerts"] = json!([{ "alertWithButtonRenderer": {} }]);
        let (result, _) = snapshot_from_pages(100, &[(None, alerted)]).await;
        assert!(!result.expect("alerted").complete);

        let (result, _) =
            snapshot_from_pages(100, &[(None, first_playlist_page(Vec::new()))]).await;
        let empty = result.expect("empty");
        assert!(empty.entries.is_empty());
        assert!(!empty.complete);

        let shapeless = json!({ "items": [playlist_item("S1", V1)] });
        let (result, _) = snapshot_from_pages(100, &[(None, shapeless)]).await;
        assert!(!result.expect("shapeless").complete);
    }

    #[test]
    fn playlist_id_parsing_rejects_missing_and_conflicting_lists() {
        assert_eq!(
            playlist_id_from_url("https://www.youtube.com/playlist?list=PLabc_-123").unwrap(),
            "PLabc_-123"
        );
        assert!(playlist_id_from_url("https://www.youtube.com/@chan/videos").is_err());
        assert!(playlist_id_from_url("https://www.youtube.com/playlist?list=PL%2F..").is_err());
        assert!(
            playlist_id_from_url("https://www.youtube.com/watch?v=x&list=PLa&list=PLb").is_err()
        );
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
    fn verified_channel_requires_the_requested_identity_and_its_own_title_badge() {
        let source = json!({"clientResource": {"imageName": "CHECK_CIRCLE_FILLED"}});
        let run = json!({"element": {"type": {"imageType": {"image": {"sources": [source]}}}}});
        let page = json!({
            "metadata": {"channelMetadataRenderer": {"externalId": CHANNEL_ID, "title": "Example"}},
            "header": {"pageHeaderRenderer": {
                "pageTitle": "Example",
                "content": {"pageHeaderViewModel": {
                    "title": {"dynamicTextViewModel": {"text": {"attachmentRuns": [{}, run]}}},
                    "metadata": {"contentMetadataViewModel": {"metadataRows": [
                        {"metadataParts": [{"text":{"content":"@Example"}}]},
                        {"metadataParts": [
                            {"text":{"content":"50 videos"}},
                            {"text":{"content":"1.23M subscribers"}}
                        ]}
                    ]}}
                }}
            }}
        });
        let channel = parse_verified_channel(&page, CHANNEL_ID).unwrap();
        assert_eq!(channel.title, "Example");
        assert_eq!(channel.subscriber_count, Some(1_230_000));
        assert_eq!(
            channel.subscriber_text.as_deref(),
            Some("1.23M subscribers")
        );
        assert_eq!(
            parse_verified_channel(&page, "UCuAXFkgsw1L7xaCfnd5JJOw"),
            None
        );
        let mut wrong = page.clone();
        wrong["header"]["pageHeaderRenderer"]["pageTitle"] = json!("Unrelated");
        assert_eq!(parse_verified_channel(&wrong, CHANNEL_ID), None);
        let mut unverified = page.clone();
        unverified["contents"] = json!([page]);
        unverified["header"]["pageHeaderRenderer"]["content"] = json!({
            "pageHeaderViewModel": {"title": {"dynamicTextViewModel": {
                "text": {"content": "CHECK_CIRCLE_FILLED", "attachmentRuns": [{"label": "Verified"}]}
            }}}
        });
        assert_eq!(parse_verified_channel(&unverified, CHANNEL_ID), None);
    }

    #[test]
    fn legacy_verified_channel_checks_badge_style_and_header_id() {
        let mut page = json!({
            "metadata": {"channelMetadataRenderer": {"externalId": CHANNEL_ID, "title": "Example"}},
            "header": {"c4TabbedHeaderRenderer": {
                "title": "Example", "channelId": CHANNEL_ID,
                "badges": [{"metadataBadgeRenderer": {
                    "style": "BADGE_STYLE_TYPE_VERIFIED", "icon": {"iconType": "CHECK_CIRCLE_THICK"}
                }}]
            }}
        });
        let channel = parse_verified_channel(&page, CHANNEL_ID).unwrap();
        assert_eq!(channel.title, "Example");
        assert_eq!(channel.subscriber_count, None);
        assert_eq!(channel.subscriber_text, None);
        page["header"]["c4TabbedHeaderRenderer"]["subscriberCountText"] =
            json!({"runs": [{"text":"4.56K"}, {"text":" subscribers"}]});
        let channel = parse_verified_channel(&page, CHANNEL_ID).unwrap();
        assert_eq!(channel.subscriber_count, Some(4_560));
        assert_eq!(
            channel.subscriber_text.as_deref(),
            Some("4.56K subscribers")
        );
        page["header"]["c4TabbedHeaderRenderer"]["channelId"] = json!("UCuAXFkgsw1L7xaCfnd5JJOw");
        assert_eq!(parse_verified_channel(&page, CHANNEL_ID), None);
        page["header"]["c4TabbedHeaderRenderer"]["channelId"] = json!(CHANNEL_ID);
        page["header"]["c4TabbedHeaderRenderer"]["badges"][0]["metadataBadgeRenderer"]["style"] =
            json!("BADGE_STYLE_TYPE_SIMPLE");
        assert_eq!(parse_verified_channel(&page, CHANNEL_ID), None);
    }

    #[test]
    fn channel_search_rejects_invalid_and_conflicting_ids_before_the_result_limit() {
        let payload = json!([
            {"channelRenderer": {"channelId": "UCinvalid"}},
            {"channelRenderer": {
                "channelId": CHANNEL_ID,
                "navigationEndpoint": {"browseEndpoint": {"browseId": "UCuAXFkgsw1L7xaCfnd5JJOw"}}
            }},
            {"channelRenderer": {
                "channelId": CHANNEL_ID,
                "navigationEndpoint": {"browseEndpoint": {"browseId": CHANNEL_ID}},
                "subscriberCountText": {"simpleText": "@Blippi"},
                "videoCountText": {"simpleText": "22M subscribers"}
            }}
        ]);
        let rows = parse_innertube_channel_search_response(&payload, 1);
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0]["channel_id"], CHANNEL_ID);
        assert_eq!(rows[0]["subtitle"], "@Blippi · 22M subscribers");
        assert_eq!(rows[0]["subscriber_count"], 22_000_000);
        assert_eq!(rows[0]["subscriber_text"], "22M subscribers");
    }

    #[test]
    fn channel_search_ignores_video_totals_and_unrelated_subscriber_mentions() {
        let payload = json!({"channelRenderer": {
            "channelId": CHANNEL_ID,
            "subscriberCountText": {"simpleText": "@Example"},
            "videoCountText": {"simpleText": "150 videos"},
            "descriptionSnippet": {"simpleText": "1B subscribers"}
        }});
        let rows = parse_innertube_channel_search_response(&payload, 1);
        assert_eq!(rows[0]["subtitle"], "@Example");
        assert!(rows[0]["subscriber_count"].is_null());
        assert!(rows[0]["subscriber_text"].is_null());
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
                                                "subscriberCountText": { "simpleText": "22,000,000 subscribers" },
                                                "descriptionSnippet": { "runs": [{ "text": "Learn with Blippi!" }] },
                                                "navigationEndpoint": { "browseEndpoint": { "canonicalBaseUrl": "/@Blippi" } },
                                                "thumbnail": { "thumbnails": [{ "url": "//yt3.ggpht.com/blippi=s176" }] }
                                            }
                                        },
                                        {"channelRenderer": {"channelId": CHANNEL_ID}},
                                        {"videoRenderer": {"videoId": V1, "ownerText": owner_byline("UCuAXFkgsw1L7xaCfnd5JJOw")}}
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
        assert_eq!(rows[0]["subtitle"], "@Blippi · 22,000,000 subscribers");
        assert_eq!(rows[0]["subscriber_count"], 22_000_000);
        assert_eq!(rows[0]["subscriber_text"], "22,000,000 subscribers");
        assert_eq!(
            rows[0]["channel_url"],
            "https://www.youtube.com/channel/UC5PYHgAzJ1wLEidB58SK6Xw"
        );
        assert_eq!(
            rows[0]["thumbnail_url"],
            "https://yt3.ggpht.com/blippi=s176"
        );
    }

    #[test]
    fn as23_validate_youtube_cdn_url_enforces_https_public_ip_and_youtube_hosts() {
        assert!(validate_youtube_cdn_url(
            "https://rr1---sn-abc.googlevideo.com/videoplayback?expire=1"
        )
        .is_ok());
        for bad in [
            "http://rr1---sn-abc.googlevideo.com/videoplayback",
            "https://cdn.example/136",
            "https://127.0.0.1/videoplayback",
            "https://169.254.169.254/latest/meta-data",
            "https://user:pass@rr1---sn-abc.googlevideo.com/videoplayback",
            "https://rr1---sn-abc.googlevideo.com:8443/videoplayback",
            "https://evil-googlevideo.com/videoplayback",
        ] {
            assert!(
                validate_youtube_cdn_url(bad).is_err(),
                "expected url={bad:?} to be rejected"
            );
        }
    }

    #[test]
    fn as79_relative_time_overflow_and_thumbnail_scheme_validation() {
        assert!(parse_relative_published_text("999999999999999999 years ago").is_none());
        assert!(parse_relative_published_text("50000 years ago").is_none());
        assert!(parse_relative_published_text("3 days ago").is_some());
        assert!(normalize_yt_thumb(Some("javascript:alert(1)")).is_none());
        assert!(normalize_yt_thumb(Some("data:text/html,boom")).is_none());
        assert!(normalize_yt_thumb(Some("https://user:pass@i.ytimg.com/vi/abc/hq.jpg")).is_none());
        assert_eq!(
            normalize_yt_thumb(Some("//i.ytimg.com/vi/abc/hq.jpg")).as_deref(),
            Some("https://i.ytimg.com/vi/abc/hq.jpg")
        );
    }

    #[tokio::test]
    async fn as25_chunk0_200_ok_multi_chunk_stream_aborts_without_buffering() {
        use axum::{body::Body, http::Response, routing::get, Router};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let app = Router::new().route(
            "/big",
            get(|| async {
                Response::builder()
                    .status(200)
                    .body(Body::from(vec![b'X'; 10 * 1024 * 1024]))
                    .unwrap()
            }),
        );
        let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        let client = reqwest::Client::new();
        let resp = client
            .get(format!("http://{addr}/big"))
            .send()
            .await
            .unwrap();
        let err = read_bounded_range_chunk(
            resp,
            0,
            CHUNK_SIZE_BYTES + 1024,
            CHUNK_SIZE_BYTES,
            &CancellationToken::new(),
        )
        .await;
        assert!(err.is_err());
        server.abort();
    }

    #[test]
    fn p1_16_youtube_cdn_redirect_validator_allows_googlevideo_and_blocks_loopback() {
        let origin = validate_youtube_cdn_url(
            "https://rr1---sn-a5mekn6k.googlevideo.com/videoplayback?expire=1999999999",
        )
        .unwrap();
        let next = resolve_and_validate_youtube_cdn_redirect(
            &origin,
            "https://rr2---sn-a5mekn6k.googlevideo.com/videoplayback?redirected=1",
        )
        .expect("302 to *.googlevideo.com must succeed");
        assert_eq!(next.host_str(), Some("rr2---sn-a5mekn6k.googlevideo.com"));

        assert!(
            resolve_and_validate_youtube_cdn_redirect(&origin, "http://127.0.0.1:8080/admin")
                .is_err(),
            "302 to loopback must fail closed"
        );
        assert!(
            resolve_and_validate_youtube_cdn_redirect(&origin, "https://evil.example/video.mp4")
                .is_err(),
            "302 to non-YouTube CDN host must fail closed"
        );
    }
}
