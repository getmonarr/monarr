//! Pure playback delivery planning derived from bounded native container headers.

use serde_json::{json, Value};

const SESSION_BUDGET_SECS: f64 = 100.0;
const MAX_DURATION_SECS: f64 = 86_400.0;
const MAX_COPY_WIDTH: u64 = 1920;
const MAX_COPY_HEIGHT: u64 = 1080;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Delivery {
    Remux,
    AudioTranscode,
    VideoTranscode,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PlaybackMode {
    DirectPlay,
    DirectStream,
    HlsFmp4,
    HlsTs,
    ProgressiveMp4Transcode,
}

impl PlaybackMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DirectPlay => "direct_play",
            Self::DirectStream => "direct_stream",
            Self::HlsFmp4 => "hls_fmp4",
            Self::HlsTs => "hls_ts",
            Self::ProgressiveMp4Transcode => "progressive_mp4_transcode",
        }
    }
}

/// Structured audio stream summary exposed for alternate-audio selection.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct AudioTrackInfo {
    pub index: usize,
    pub audio_ordinal: usize,
    pub codec: String,
    pub channels: u64,
    pub language: Option<String>,
    pub title: Option<String>,
}

/// Client playback capability profile used for P15-B codec/container/resolution/bitrate negotiation.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientCapabilities {
    pub containers: Vec<String>,
    pub video_codecs: Vec<String>,
    pub audio_codecs: Vec<String>,
    pub max_width: Option<u64>,
    pub max_height: Option<u64>,
    pub max_audio_channels: Option<u64>,
    pub max_bitrate_bps: Option<u64>,
    pub supports_native_hls: bool,
    pub supports_hls_fmp4: bool,
    pub supports_mse_hls: bool,
    pub supports_progressive_mp4: bool,
    pub allow_stream_copy: bool,
    pub allow_video_transcode: bool,
    pub preferred_audio_index: Option<usize>,
    pub preferred_audio_ordinal: Option<usize>,
}

impl ClientCapabilities {
    pub fn default_browser(allow_stream_copy: bool) -> Self {
        Self {
            containers: vec!["mp4".into()],
            video_codecs: vec!["h264".into()],
            audio_codecs: vec!["aac".into()],
            max_width: Some(MAX_COPY_WIDTH),
            max_height: Some(MAX_COPY_HEIGHT),
            max_audio_channels: Some(2),
            max_bitrate_bps: None,
            supports_native_hls: true,
            supports_hls_fmp4: false,
            supports_mse_hls: true,
            supports_progressive_mp4: true,
            allow_stream_copy,
            allow_video_transcode: true,
            preferred_audio_index: None,
            preferred_audio_ordinal: None,
        }
    }

    fn supports_container(&self, normalized: &str) -> bool {
        self.containers
            .iter()
            .any(|c| c.trim().eq_ignore_ascii_case(normalized))
    }

    pub(super) fn supports_video_codec(&self, codec: &str) -> bool {
        self.video_codecs
            .iter()
            .any(|c| c.trim().eq_ignore_ascii_case(codec))
    }

    pub(super) fn supports_audio_codec(&self, codec: &str) -> bool {
        self.audio_codecs
            .iter()
            .any(|c| c.trim().eq_ignore_ascii_case(codec))
    }

    fn supports_hls(&self) -> bool {
        self.supports_native_hls || self.supports_mse_hls
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct NegotiatedPlayback {
    pub mode: PlaybackMode,
    pub delivery: Delivery,
    pub direct_mp4: bool,
    pub container: &'static str,
    pub reason: &'static str,
    pub supported: bool,
    pub has_audio: bool,
    pub audio_stream_index: usize,
    pub audio_ordinal: usize,
}

impl NegotiatedPlayback {
    // A manual HLS fallback from direct play still needs the mux budget check.
    // For negotiated streams, the legacy summary cannot distinguish audio tracks.
    pub(super) fn hls_delivery(self, plan: Plan) -> Delivery {
        if self.mode == PlaybackMode::DirectPlay {
            plan.delivery
        } else {
            self.delivery
        }
    }

    pub fn summary(&self) -> Value {
        let hls = match self.delivery {
            Delivery::Remux => "remux",
            Delivery::AudioTranscode => "audio_transcode",
            Delivery::VideoTranscode => "video_transcode",
        };
        json!({
            "supported": self.supported,
            "mode": self.mode.as_str(),
            "delivery": hls,
            "direct_mp4": self.direct_mp4,
            "container": self.container,
            "reason": self.reason,
            "audio_stream_index": self.has_audio.then_some(self.audio_stream_index),
            "audio_ordinal": self.has_audio.then_some(self.audio_ordinal),
        })
    }
}

/// Extract ordered audio track descriptors from a verified container probe header.
pub fn extract_audio_tracks(header: Option<&Value>) -> Vec<AudioTrackInfo> {
    let Some(streams) = header
        .and_then(|root| root.get("streams"))
        .and_then(Value::as_array)
    else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for (fallback_idx, stream) in streams.iter().enumerate() {
        if stream.get("codec_type").and_then(Value::as_str) != Some("audio") {
            continue;
        }
        let Some(codec) = stream.get("codec_name").and_then(Value::as_str) else {
            continue;
        };
        if codec.trim().is_empty() {
            continue;
        }
        let index = stream
            .get("index")
            .and_then(Value::as_u64)
            .and_then(|v| usize::try_from(v).ok())
            .unwrap_or(fallback_idx);
        let channels = stream.get("channels").and_then(Value::as_u64).unwrap_or(0);
        let tags = stream.get("tags");
        let language = tags
            .and_then(|t| t.get("language"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let title = tags
            .and_then(|t| t.get("title"))
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);
        let audio_ordinal = out.len();
        out.push(AudioTrackInfo {
            index,
            audio_ordinal,
            codec: codec.to_string(),
            channels,
            language,
            title,
        });
    }
    out
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Plan {
    pub delivery: Delivery,
    pub direct_mp4: bool,
}

impl Plan {
    pub(super) fn from_header(
        header: Option<&Value>,
        file_size: u64,
        session_bytes: u64,
        allow_stream_copy: bool,
    ) -> Self {
        let fallback = Self {
            delivery: Delivery::VideoTranscode,
            direct_mp4: false,
        };
        let Some(root) = header else { return fallback };
        let Some(format) = root.get("format") else {
            return fallback;
        };
        let Some(format_name) = format.get("format_name").and_then(Value::as_str) else {
            return fallback;
        };
        let Some(streams) = root.get("streams").and_then(Value::as_array) else {
            return fallback;
        };
        let Some((video, audio)) = classify_streams(streams) else {
            return fallback;
        };
        if matches!(format_name, "mov,mp4,m4a,3gp,3g2,mj2" | "mp4") {
            return Self {
                delivery: Delivery::VideoTranscode,
                direct_mp4: is_valid_mp4_direct(video, audio),
            };
        }
        if !allow_stream_copy || !matches!(format_name, "matroska,webm" | "matroska") {
            return fallback;
        }
        let Some(duration) = parse_duration(format) else {
            return fallback;
        };
        if !within_session_budget(file_size, session_bytes, duration) {
            return fallback;
        }
        Self {
            delivery: mkv_delivery(video, audio),
            direct_mp4: false,
        }
    }

    pub fn summary(&self) -> Value {
        let hls = match self.delivery {
            Delivery::Remux => "remux",
            Delivery::AudioTranscode => "audio_transcode",
            Delivery::VideoTranscode => "video_transcode",
        };
        json!({ "direct_mp4": self.direct_mp4, "hls": hls })
    }

    /// Explicit P15-B capability negotiation across `direct_play`, `direct_stream`,
    /// `hls_fmp4`, `hls_ts`, and `progressive_mp4_transcode` based on client codecs,
    /// containers, resolution, channel count, bitrate cap, and HLS support.
    pub fn negotiate(
        header: Option<&Value>,
        file_size: u64,
        session_bytes: u64,
        caps: &ClientCapabilities,
    ) -> NegotiatedPlayback {
        Self::negotiate_with_audio_selection(
            header,
            file_size,
            session_bytes,
            caps,
            caps.preferred_audio_index,
            caps.preferred_audio_ordinal,
        )
    }

    /// Negotiate playback delivery for an optional legacy preferred audio selector (`index` or `audio_ordinal`).
    pub fn negotiate_with_audio(
        header: Option<&Value>,
        file_size: u64,
        session_bytes: u64,
        caps: &ClientCapabilities,
        preferred_audio_index: Option<usize>,
    ) -> NegotiatedPlayback {
        Self::negotiate_with_audio_selection(
            header,
            file_size,
            session_bytes,
            caps,
            preferred_audio_index,
            None,
        )
    }

    /// Negotiate playback delivery with unambiguous stream index vs ordinal selection.
    pub fn negotiate_with_audio_strict(
        header: Option<&Value>,
        file_size: u64,
        session_bytes: u64,
        caps: &ClientCapabilities,
        audio_stream_index: Option<usize>,
        audio_ordinal: Option<usize>,
    ) -> NegotiatedPlayback {
        Self::negotiate_with_audio_selection_inner(
            header,
            file_size,
            session_bytes,
            caps,
            audio_stream_index,
            audio_ordinal,
            true,
        )
    }

    fn negotiate_with_audio_selection(
        header: Option<&Value>,
        file_size: u64,
        session_bytes: u64,
        caps: &ClientCapabilities,
        preferred_audio_index: Option<usize>,
        preferred_audio_ordinal: Option<usize>,
    ) -> NegotiatedPlayback {
        Self::negotiate_with_audio_selection_inner(
            header,
            file_size,
            session_bytes,
            caps,
            preferred_audio_index,
            preferred_audio_ordinal,
            false,
        )
    }

    fn negotiate_with_audio_selection_inner(
        header: Option<&Value>,
        file_size: u64,
        session_bytes: u64,
        caps: &ClientCapabilities,
        preferred_audio_index: Option<usize>,
        preferred_audio_ordinal: Option<usize>,
        strict_stream_index: bool,
    ) -> NegotiatedPlayback {
        let has_audio = header
            .and_then(|h| h["streams"].as_array())
            .is_none_or(|streams| streams.iter().any(|s| s["codec_type"] == "audio"));
        let audio_target_ok = !has_audio || caps.supports_audio_codec("aac");
        let transcode_mode = |prefer_fmp4: bool| -> (PlaybackMode, &'static str) {
            if !caps.supports_hls() {
                (PlaybackMode::ProgressiveMp4Transcode, "mp4")
            } else if prefer_fmp4 && caps.supports_hls_fmp4 {
                (PlaybackMode::HlsFmp4, "fmp4")
            } else {
                (PlaybackMode::HlsTs, "mpegts")
            }
        };

        let transcode_supported = |reason: &'static str| -> (bool, &'static str) {
            if !caps.allow_video_transcode {
                return (false, "transcoding_disabled_for_incompatible_media");
            }
            if !caps.supports_hls() {
                if !caps.supports_progressive_mp4
                    || !caps.supports_video_codec("h264")
                    || !audio_target_ok
                {
                    return (false, "unsupported_client_codec_and_container_combination");
                }
                return (true, "hls_unavailable_progressive_fallback");
            }
            if !caps.supports_video_codec("h264") || !audio_target_ok {
                return (false, "unsupported_client_codec_combination");
            }
            (true, reason)
        };

        let fallback =
            |reason: &'static str, audio_idx: usize, audio_ord: usize| -> NegotiatedPlayback {
                let (mode, container) = transcode_mode(caps.supports_hls_fmp4);
                let (supported, eff_reason) = transcode_supported(reason);
                NegotiatedPlayback {
                    mode,
                    delivery: Delivery::VideoTranscode,
                    direct_mp4: false,
                    container,
                    reason: eff_reason,
                    supported,
                    has_audio,
                    audio_stream_index: audio_idx,
                    audio_ordinal: audio_ord,
                }
            };

        let Some(root) = header else {
            return fallback("missing_or_unprobed_header", 0, 0);
        };
        let Some(format) = root.get("format") else {
            return fallback("missing_or_unprobed_header", 0, 0);
        };
        let Some(format_name) = format.get("format_name").and_then(Value::as_str) else {
            return fallback("missing_or_unprobed_header", 0, 0);
        };
        let Some(streams) = root.get("streams").and_then(Value::as_array) else {
            return fallback("missing_or_unprobed_header", 0, 0);
        };
        let Some((video, audio, audio_stream_index, audio_ordinal, multi_audio)) =
            select_video_and_audio_with_mode(
                streams,
                preferred_audio_index,
                preferred_audio_ordinal,
                strict_stream_index,
            )
        else {
            if preferred_audio_index.is_some() || preferred_audio_ordinal.is_some() {
                return NegotiatedPlayback {
                    mode: PlaybackMode::ProgressiveMp4Transcode,
                    delivery: Delivery::VideoTranscode,
                    direct_mp4: false,
                    container: "mp4",
                    reason: "requested_audio_stream_not_found",
                    supported: false,
                    has_audio,
                    audio_stream_index: 0,
                    audio_ordinal: 0,
                };
            }
            return fallback("ambiguous_or_unsupported_streams", 0, 0);
        };

        let Some(src_container) = canonical_container(format_name) else {
            return fallback(
                "unsupported_source_container",
                audio_stream_index,
                audio_ordinal,
            );
        };
        let Some(v_codec) = video.get("codec_name").and_then(Value::as_str) else {
            return fallback("video_codec_unsupported", audio_stream_index, audio_ordinal);
        };
        let a_codec = audio.and_then(|a| a["codec_name"].as_str());
        if has_audio && a_codec.is_none() {
            return fallback("audio_codec_unsupported", audio_stream_index, audio_ordinal);
        };
        let width = video.get("width").and_then(Value::as_u64).unwrap_or(0);
        let height = video.get("height").and_then(Value::as_u64).unwrap_or(0);
        let raw_channels = audio.and_then(|a| a["channels"].as_u64());
        // `monarr-probe` omits `channels` on non-AAC MP4 audio tracks (AC3/EAC3/Opus/FLAC/ALAC).
        // Avoid forcing full VideoTranscode when video is valid; gate DirectPlay safely via channels_ok.
        let channels_unknown_non_aac_mp4 = src_container == "mp4"
            && a_codec != Some("aac")
            && matches!(raw_channels, None | Some(0));
        let channels = raw_channels.unwrap_or(0);
        if width == 0
            || height == 0
            || (has_audio && !channels_unknown_non_aac_mp4 && (channels == 0 || channels > 8))
        {
            return fallback(
                "invalid_stream_dimensions_or_channels",
                audio_stream_index,
                audio_ordinal,
            );
        }

        let duration = parse_duration(format);
        let bitrate_bps = estimate_bitrate_bps(format, file_size, duration);

        let container_ok = caps.supports_container(src_container);
        let video_ok = caps.supports_video_codec(v_codec);
        let res_ok = caps.max_width.is_none_or(|mw| width <= mw)
            && caps.max_height.is_none_or(|mh| height <= mh);
        let channels_ok = if channels_unknown_non_aac_mp4 {
            caps.max_audio_channels.is_none()
        } else {
            caps.max_audio_channels.is_none_or(|mc| channels <= mc)
        };
        let audio_ok = a_codec.is_none_or(|codec| caps.supports_audio_codec(codec) && channels_ok);
        let bitrate_ok = match (caps.max_bitrate_bps, bitrate_bps) {
            (Some(max_bps), Some(actual_bps)) => actual_bps <= max_bps,
            (Some(_), None) => false,
            (None, _) => true,
        };

        let default_audio_selected = !multi_audio || audio_ordinal == 0;
        if container_ok && video_ok && audio_ok && res_ok && bitrate_ok && default_audio_selected {
            return NegotiatedPlayback {
                mode: PlaybackMode::DirectPlay,
                delivery: Delivery::Remux,
                direct_mp4: src_container == "mp4",
                container: src_container,
                reason: "direct_play_supported",
                supported: true,
                has_audio,
                audio_stream_index,
                audio_ordinal,
            };
        }

        let budget_ok =
            duration.is_some_and(|d| within_session_budget(file_size, session_bytes, d));
        // A browser can advertise Opus in WebM or FLAC in an audio element
        // without supporting that audio in an HLS or MP4 source buffer.
        // Keep direct playback unchanged. Prefer AAC when repackaging.
        let mux_audio_ok =
            audio_ok && (!has_audio || a_codec == Some("aac") || !caps.supports_audio_codec("aac"));
        let hls_copyable_video = matches!(v_codec, "h264")
            || (matches!(v_codec, "hevc" | "av1") && caps.supports_hls_fmp4);
        let prefers_fmp4 = caps.supports_hls_fmp4
            && (matches!(v_codec, "hevc" | "av1") || !matches!(v_codec, "h264"));

        // DirectStream: codecs, resolution, channels, and bitrate are all client-compatible; container remux or alternate audio isolation.
        if (!container_ok || !default_audio_selected)
            && video_ok
            && mux_audio_ok
            && res_ok
            && bitrate_ok
            && caps.allow_stream_copy
            && budget_ok
            && hls_copyable_video
        {
            if !caps.supports_hls() {
                let (supported, reason) = if !caps.supports_progressive_mp4 {
                    (false, "unsupported_client_codec_and_container_combination")
                } else {
                    (true, "hls_unavailable_progressive_fallback")
                };
                return NegotiatedPlayback {
                    mode: PlaybackMode::ProgressiveMp4Transcode,
                    delivery: Delivery::Remux,
                    direct_mp4: false,
                    container: "mp4",
                    reason,
                    supported,
                    has_audio,
                    audio_stream_index,
                    audio_ordinal,
                };
            }
            let container = if prefers_fmp4 || caps.supports_hls_fmp4 {
                "fmp4"
            } else {
                "mpegts"
            };
            return NegotiatedPlayback {
                mode: PlaybackMode::DirectStream,
                delivery: Delivery::Remux,
                direct_mp4: false,
                container,
                reason: "container_remux_direct_stream",
                supported: true,
                has_audio,
                audio_stream_index,
                audio_ordinal,
            };
        }

        // AudioTranscode: video stream can be copied cleanly, only audio codec or channels need conversion.
        if video_ok
            && res_ok
            && bitrate_ok
            && !mux_audio_ok
            && caps.allow_stream_copy
            && budget_ok
            && hls_copyable_video
        {
            let (mode, container) = transcode_mode(prefers_fmp4 || caps.supports_hls_fmp4);
            let (supported, eff_reason) = if !caps.supports_hls() {
                if !caps.supports_progressive_mp4 || !caps.supports_audio_codec("aac") {
                    (false, "unsupported_client_codec_and_container_combination")
                } else {
                    (true, "hls_unavailable_progressive_fallback")
                }
            } else if !caps.supports_audio_codec("aac") {
                (false, "unsupported_client_audio_codec_combination")
            } else if audio_ok {
                (true, "audio_conversion_for_delivery_container")
            } else {
                (true, "audio_codec_or_channels_exceed_client")
            };
            return NegotiatedPlayback {
                mode,
                delivery: Delivery::AudioTranscode,
                direct_mp4: false,
                container,
                reason: eff_reason,
                supported,
                has_audio,
                audio_stream_index,
                audio_ordinal,
            };
        }

        let reason = if !video_ok {
            "video_codec_unsupported"
        } else if !res_ok {
            "resolution_exceeds_client_max"
        } else if !bitrate_ok {
            "bitrate_exceeds_client_max"
        } else if !caps.allow_stream_copy {
            "stream_copy_disabled"
        } else if !budget_ok {
            "session_disk_budget_exceeded"
        } else {
            "video_transcode_required"
        };
        let (mode, container) = transcode_mode(prefers_fmp4 || caps.supports_hls_fmp4);
        let (supported, eff_reason) = transcode_supported(reason);
        NegotiatedPlayback {
            mode,
            delivery: Delivery::VideoTranscode,
            direct_mp4: false,
            container,
            reason: eff_reason,
            supported,
            has_audio,
            audio_stream_index,
            audio_ordinal,
        }
    }
}

fn canonical_container(format_name: &str) -> Option<&'static str> {
    if matches!(format_name, "mov,mp4,m4a,3gp,3g2,mj2" | "mp4") {
        Some("mp4")
    } else if matches!(format_name, "matroska,webm" | "matroska") {
        Some("mkv")
    } else if format_name == "webm" {
        Some("webm")
    } else {
        None
    }
}

fn estimate_bitrate_bps(format: &Value, file_size: u64, duration_secs: Option<f64>) -> Option<u64> {
    if let Some(raw) = format.get("bit_rate") {
        if let Some(bps) = raw
            .as_str()
            .and_then(|s| s.parse::<u64>().ok())
            .or_else(|| raw.as_u64())
        {
            if bps > 0 {
                return Some(bps);
            }
        }
    }
    let dur = duration_secs?;
    if file_size == 0 || dur <= 0.0 || !dur.is_finite() {
        return None;
    }
    let bps = ((file_size as f64) * 8.0 / dur).round();
    (bps.is_finite() && bps > 0.0).then_some(bps as u64)
}

fn is_attached_pic_or_cover(stream: &Value, codec: &str) -> bool {
    let attached = stream
        .get("disposition")
        .and_then(|d| d.get("attached_pic"))
        .and_then(Value::as_u64)
        == Some(1);
    attached || matches!(codec, "mjpeg" | "png" | "bmp" | "webp" | "gif")
}

fn select_video_and_audio_with_mode(
    streams: &[Value],
    preferred_audio_index: Option<usize>,
    preferred_audio_ordinal: Option<usize>,
    strict_stream_index: bool,
) -> Option<(&Value, Option<&Value>, usize, usize, bool)> {
    let mut video = None;
    let mut audio_streams: Vec<(usize, usize, &Value)> = Vec::new();
    for (fallback_idx, stream) in streams.iter().enumerate() {
        let kind = stream.get("codec_type").and_then(Value::as_str)?;
        let codec = stream.get("codec_name").and_then(Value::as_str)?;
        if codec.is_empty() {
            return None;
        }
        match kind {
            "video" => {
                if video.is_some() {
                    if is_attached_pic_or_cover(stream, codec) {
                        continue;
                    }
                    return None;
                }
                if is_attached_pic_or_cover(stream, codec) {
                    continue;
                }
                video = Some(stream);
            }
            "audio" => {
                let idx = stream
                    .get("index")
                    .and_then(Value::as_u64)
                    .and_then(|v| usize::try_from(v).ok())
                    .unwrap_or(fallback_idx);
                let ord = audio_streams.len();
                audio_streams.push((idx, ord, stream));
            }
            "subtitle" => {}
            _ => return None,
        }
    }
    if audio_streams.is_empty()
        && preferred_audio_index.is_none()
        && preferred_audio_ordinal.is_none()
    {
        return Some((video?, None, 0, 0, false));
    }
    let multi_audio = audio_streams.len() > 1;
    let chosen = if let Some(ord) = preferred_audio_ordinal {
        if let Some(pref_idx) = preferred_audio_index {
            audio_streams
                .iter()
                .find(|(idx, o, _)| *idx == pref_idx && *o == ord)
                .copied()
        } else {
            audio_streams.get(ord).copied()
        }
    } else if let Some(pref) = preferred_audio_index {
        if strict_stream_index {
            audio_streams
                .iter()
                .find(|(idx, _, _)| *idx == pref)
                .copied()
        } else {
            audio_streams
                .iter()
                .find(|(idx, _, _)| *idx == pref)
                .or_else(|| audio_streams.get(pref))
                .copied()
        }
    } else {
        audio_streams.first().copied()
    }?;
    Some((video?, Some(chosen.2), chosen.0, chosen.1, multi_audio))
}

fn classify_streams(streams: &[Value]) -> Option<(&Value, Option<&Value>)> {
    let mut video = None;
    let mut audio = None;
    for stream in streams {
        let kind = stream.get("codec_type").and_then(Value::as_str)?;
        let codec = stream.get("codec_name").and_then(Value::as_str)?;
        if codec.is_empty() {
            return None;
        }
        match kind {
            "video" if video.is_none() => video = Some(stream),
            "audio" if audio.is_none() => audio = Some(stream),
            "subtitle" => {}
            _ => return None,
        }
    }
    Some((video?, audio))
}

fn parse_duration(format: &Value) -> Option<f64> {
    let raw = format.get("duration")?;
    let secs = raw
        .as_str()
        .and_then(|s| s.parse::<f64>().ok())
        .or_else(|| raw.as_f64())?;
    (secs.is_finite() && secs > 0.0 && secs <= MAX_DURATION_SECS).then_some(secs)
}

fn within_session_budget(file_size: u64, session_bytes: u64, duration_secs: f64) -> bool {
    if file_size == 0 || session_bytes == 0 {
        return false;
    }
    let projected = (file_size as f64 / duration_secs) * SESSION_BUDGET_SECS;
    projected.is_finite() && projected <= session_bytes as f64
}

fn is_valid_mp4_direct(video: &Value, audio: Option<&Value>) -> bool {
    let v_codec = video.get("codec_name").and_then(Value::as_str);
    let width = video.get("width").and_then(Value::as_u64).unwrap_or(0);
    let height = video.get("height").and_then(Value::as_u64).unwrap_or(0);
    if v_codec != Some("h264") || width == 0 || height == 0 {
        return false;
    }
    let Some(audio) = audio else {
        return true;
    };
    let a_codec = audio.get("codec_name").and_then(Value::as_str);
    let channels = audio.get("channels").and_then(Value::as_u64).unwrap_or(0);
    let sample_rate = audio
        .get("sample_rate")
        .and_then(Value::as_str)
        .and_then(|s| s.parse::<u32>().ok())
        .unwrap_or(0);
    a_codec == Some("aac") && (1..=8).contains(&channels) && sample_rate > 0
}

fn mkv_delivery(video: &Value, audio: Option<&Value>) -> Delivery {
    let v_codec = video.get("codec_name").and_then(Value::as_str);
    let width = video.get("width").and_then(Value::as_u64).unwrap_or(0);
    let height = video.get("height").and_then(Value::as_u64).unwrap_or(0);
    if v_codec != Some("h264")
        || width == 0
        || height == 0
        || width > MAX_COPY_WIDTH
        || height > MAX_COPY_HEIGHT
    {
        return Delivery::VideoTranscode;
    }
    let Some(audio) = audio else {
        return Delivery::Remux;
    };
    let a_codec = audio.get("codec_name").and_then(Value::as_str);
    let channels = audio.get("channels").and_then(Value::as_u64).unwrap_or(0);
    if channels == 0 || channels > 8 {
        return Delivery::VideoTranscode;
    }
    match a_codec {
        Some("aac") if channels <= 2 => Delivery::Remux,
        Some("aac" | "ac3" | "eac3") => Delivery::AudioTranscode,
        _ => Delivery::VideoTranscode,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn mkv_header(width: u64, height: u64, audio_codec: &str, channels: u64) -> Value {
        json!({
            "format": { "format_name": "matroska,webm", "duration": "1000.000000" },
            "streams": [
                { "index": 0, "codec_type": "video", "codec_name": "h264", "width": width, "height": height },
                { "index": 1, "codec_type": "audio", "codec_name": audio_codec, "channels": channels }
            ]
        })
    }

    #[test]
    fn positive_remux_h264_aac_stereo_mkv() {
        let hdr = mkv_header(1920, 1080, "aac", 2);
        let plan = Plan::from_header(Some(&hdr), 200_000_000, 50_000_000, true);
        assert_eq!(plan.delivery, Delivery::Remux);
        assert!(!plan.direct_mp4);
        assert_eq!(
            plan.summary(),
            json!({ "direct_mp4": false, "hls": "remux" })
        );
    }

    #[test]
    fn ac3_and_multichannel_aac_convert_audio_only() {
        for (codec, ch) in [("ac3", 6), ("eac3", 6), ("aac", 6)] {
            let hdr = mkv_header(1280, 720, codec, ch);
            let plan = Plan::from_header(Some(&hdr), 200_000_000, 50_000_000, true);
            assert_eq!(plan.delivery, Delivery::AudioTranscode);
            assert_eq!(
                plan.summary(),
                json!({ "direct_mp4": false, "hls": "audio_transcode" })
            );
        }
    }

    #[test]
    fn mp4_direct_prefers_direct_mp4_while_hls_converts() {
        let hdr = json!({
            "format": { "format_name": "mov,mp4,m4a,3gp,3g2,mj2", "duration": "600.000000" },
            "streams": [
                { "index": 0, "codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080 },
                { "index": 1, "codec_type": "audio", "codec_name": "aac", "channels": 2, "sample_rate": "48000" }
            ]
        });
        let plan = Plan::from_header(Some(&hdr), 200_000_000, 50_000_000, true);
        assert_eq!(plan.delivery, Delivery::VideoTranscode);
        assert!(plan.direct_mp4);
        assert_eq!(
            plan.summary(),
            json!({ "direct_mp4": true, "hls": "video_transcode" })
        );
    }

    #[test]
    fn hw_or_disallowed_stream_copy_forces_video_transcode() {
        let hdr = mkv_header(1920, 1080, "aac", 2);
        let plan = Plan::from_header(Some(&hdr), 200_000_000, 50_000_000, false);
        assert_eq!(plan.delivery, Delivery::VideoTranscode);
        assert!(!plan.direct_mp4);
    }

    #[test]
    fn multiple_tracks_force_video_transcode_but_allow_subtitles() {
        let with_sub = json!({
            "format": { "format_name": "matroska,webm", "duration": "1000.000000" },
            "streams": [
                { "index": 0, "codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080 },
                { "index": 1, "codec_type": "audio", "codec_name": "aac", "channels": 2 },
                { "index": 2, "codec_type": "subtitle", "codec_name": "subrip" }
            ]
        });
        assert_eq!(
            Plan::from_header(Some(&with_sub), 200_000_000, 50_000_000, true).delivery,
            Delivery::Remux
        );

        let two_audio = json!({
            "format": { "format_name": "matroska,webm", "duration": "1000.000000" },
            "streams": [
                { "index": 0, "codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080 },
                { "index": 1, "codec_type": "audio", "codec_name": "aac", "channels": 2 },
                { "index": 2, "codec_type": "audio", "codec_name": "ac3", "channels": 6 }
            ]
        });
        assert_eq!(
            Plan::from_header(Some(&two_audio), 200_000_000, 50_000_000, true).delivery,
            Delivery::VideoTranscode
        );
    }

    #[test]
    fn oversized_dimensions_or_budget_force_video_transcode() {
        let uhd = mkv_header(3840, 2160, "aac", 2);
        assert_eq!(
            Plan::from_header(Some(&uhd), 200_000_000, 50_000_000, true).delivery,
            Delivery::VideoTranscode
        );

        let hd = mkv_header(1920, 1080, "aac", 2);
        assert_eq!(
            Plan::from_header(Some(&hd), 1_000_000_000, 50_000_000, true).delivery,
            Delivery::VideoTranscode
        );
    }

    #[test]
    fn unknown_or_missing_metadata_forces_video_transcode() {
        assert_eq!(
            Plan::from_header(None, 200_000_000, 50_000_000, true).delivery,
            Delivery::VideoTranscode
        );
        let dts = mkv_header(1920, 1080, "dts", 6);
        assert_eq!(
            Plan::from_header(Some(&dts), 200_000_000, 50_000_000, true).delivery,
            Delivery::VideoTranscode
        );
        let bad_fmt = json!({
            "format": { "format_name": "avi", "duration": "1000.000000" },
            "streams": [
                { "index": 0, "codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080 },
                { "index": 1, "codec_type": "audio", "codec_name": "aac", "channels": 2 }
            ]
        });
        let plan = Plan::from_header(Some(&bad_fmt), 200_000_000, 50_000_000, true);
        assert_eq!(plan.delivery, Delivery::VideoTranscode);
        assert!(!plan.direct_mp4);
    }

    #[test]
    fn p15b_negotiate_distinguishes_direct_play_direct_stream_hls_fmp4_hls_ts_and_progressive_mp4()
    {
        let mp4_h264_aac = json!({
            "format": { "format_name": "mov,mp4,m4a,3gp,3g2,mj2", "duration": "1000.0", "bit_rate": "4000000" },
            "streams": [
                { "index": 0, "codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080 },
                { "index": 1, "codec_type": "audio", "codec_name": "aac", "channels": 2, "sample_rate": "48000" }
            ]
        });
        let browser = ClientCapabilities::default_browser(true);
        let direct = Plan::negotiate(Some(&mp4_h264_aac), 500_000_000, 100_000_000, &browser);
        assert_eq!(direct.mode, PlaybackMode::DirectPlay);
        assert!(direct.direct_mp4);
        assert_eq!(direct.reason, "direct_play_supported");

        // MKV with client-supported H.264 + AAC stereo negotiates DirectStream (container remux only).
        let mkv_h264_aac = mkv_header(1920, 1080, "aac", 2);
        let stream = Plan::negotiate(Some(&mkv_h264_aac), 200_000_000, 50_000_000, &browser);
        assert_eq!(stream.mode, PlaybackMode::DirectStream);
        assert_eq!(stream.delivery, Delivery::Remux);
        assert_eq!(stream.container, "mpegts");
        assert_eq!(stream.reason, "container_remux_direct_stream");

        // MKV with HEVC + AC3 on fMP4-capable HEVC client negotiates HLS fMP4 audio transcode.
        let mkv_hevc_ac3 = json!({
            "format": { "format_name": "matroska,webm", "duration": "1000.0", "bit_rate": "8000000" },
            "streams": [
                { "index": 0, "codec_type": "video", "codec_name": "hevc", "width": 3840, "height": 2160 },
                { "index": 1, "codec_type": "audio", "codec_name": "ac3", "channels": 6 }
            ]
        });
        let fmp4_client = ClientCapabilities {
            containers: vec!["mp4".into()],
            video_codecs: vec!["h264".into(), "hevc".into()],
            audio_codecs: vec!["aac".into()],
            max_width: Some(3840),
            max_height: Some(2160),
            max_audio_channels: Some(2),
            max_bitrate_bps: Some(20_000_000),
            supports_native_hls: true,
            supports_hls_fmp4: true,
            supports_mse_hls: false,
            supports_progressive_mp4: true,
            allow_stream_copy: true,
            allow_video_transcode: true,
            preferred_audio_index: None,
            preferred_audio_ordinal: None,
        };
        let fmp4 = Plan::negotiate(Some(&mkv_hevc_ac3), 200_000_000, 50_000_000, &fmp4_client);
        assert!(fmp4.supported);
        assert_eq!(fmp4.mode, PlaybackMode::HlsFmp4);
        assert_eq!(fmp4.delivery, Delivery::AudioTranscode);
        assert_eq!(fmp4.container, "fmp4");
        assert_eq!(fmp4.reason, "audio_codec_or_channels_exceed_client");

        // Bitrate cap exceeded forces VideoTranscode over HLS TS on browser baseline.
        let low_bitrate_browser = ClientCapabilities {
            max_bitrate_bps: Some(2_000_000),
            ..browser.clone()
        };
        let capped = Plan::negotiate(
            Some(&mp4_h264_aac),
            500_000_000,
            100_000_000,
            &low_bitrate_browser,
        );
        assert!(capped.supported);
        assert_eq!(capped.mode, PlaybackMode::HlsTs);
        assert_eq!(capped.delivery, Delivery::VideoTranscode);
        assert_eq!(capped.container, "mpegts");
        assert_eq!(capped.reason, "bitrate_exceeds_client_max");

        // Client with neither native HLS nor MSE HLS falls back cleanly to ProgressiveMp4Transcode.
        let no_hls_client = ClientCapabilities {
            supports_native_hls: false,
            supports_mse_hls: false,
            supports_hls_fmp4: false,
            ..browser.clone()
        };
        let prog = Plan::negotiate(Some(&mkv_hevc_ac3), 200_000_000, 50_000_000, &no_hls_client);
        assert!(prog.supported);
        assert_eq!(prog.mode, PlaybackMode::ProgressiveMp4Transcode);
        assert_eq!(prog.delivery, Delivery::VideoTranscode);
        assert_eq!(prog.container, "mp4");
        assert_eq!(prog.reason, "hls_unavailable_progressive_fallback");

        // Client rejecting all supported server codecs/containers fails pre-playback cleanly.
        let incompatible = ClientCapabilities {
            containers: vec!["ogg".into()],
            video_codecs: vec!["theora".into()],
            audio_codecs: vec!["vorbis".into()],
            supports_native_hls: false,
            supports_mse_hls: false,
            supports_hls_fmp4: false,
            supports_progressive_mp4: false,
            ..browser
        };
        let rejected = Plan::negotiate(Some(&mkv_hevc_ac3), 200_000_000, 50_000_000, &incompatible);
        assert!(!rejected.supported);
        assert_eq!(
            rejected.reason,
            "unsupported_client_codec_and_container_combination"
        );
    }

    #[test]
    fn p15b_negotiate_selects_alternate_audio_stream_and_rejects_missing_index() {
        let multi_audio = json!({
            "format": { "format_name": "matroska,webm", "duration": "1000.0", "bit_rate": "4000000" },
            "streams": [
                { "index": 0, "codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080 },
                { "index": 1, "codec_type": "audio", "codec_name": "ac3", "channels": 6, "tags": { "language": "eng", "title": "English 5.1" } },
                { "index": 2, "codec_type": "audio", "codec_name": "aac", "channels": 2, "tags": { "language": "jpn", "title": "Japanese Stereo" } }
            ]
        });
        let tracks = extract_audio_tracks(Some(&multi_audio));
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[1].index, 2);
        assert_eq!(tracks[1].audio_ordinal, 1);
        assert_eq!(tracks[1].language.as_deref(), Some("jpn"));

        let browser = ClientCapabilities::default_browser(true);
        let legacy = Plan::from_header(Some(&multi_audio), 200_000_000, 50_000_000, true);
        assert_eq!(legacy.delivery, Delivery::VideoTranscode);
        let primary = Plan::negotiate_with_audio(
            Some(&multi_audio),
            200_000_000,
            50_000_000,
            &browser,
            Some(1),
        );
        assert_eq!(primary.audio_ordinal, 0);
        assert_eq!(primary.hls_delivery(legacy), Delivery::AudioTranscode);
        let alt = Plan::negotiate_with_audio(
            Some(&multi_audio),
            200_000_000,
            50_000_000,
            &browser,
            Some(2),
        );
        assert!(alt.supported);
        assert_eq!(alt.mode, PlaybackMode::DirectStream);
        assert_eq!(alt.delivery, Delivery::Remux);
        assert_eq!(alt.hls_delivery(legacy), Delivery::Remux);
        assert_eq!(alt.audio_stream_index, 2);
        assert_eq!(alt.audio_ordinal, 1);

        let missing = Plan::negotiate_with_audio(
            Some(&multi_audio),
            200_000_000,
            50_000_000,
            &browser,
            Some(9),
        );
        assert!(!missing.supported);
        assert_eq!(missing.reason, "requested_audio_stream_not_found");
    }

    #[test]
    fn mp4_non_aac_missing_channels_negotiates_audio_transcode_not_video_transcode() {
        let mp4_h264_ac3 = json!({
            "format": { "format_name": "mov,mp4,m4a,3gp,3g2,mj2", "duration": "1000.0", "bit_rate": "4000000" },
            "streams": [
                { "index": 0, "codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080 },
                { "index": 1, "codec_type": "audio", "codec_name": "ac3" }
            ]
        });
        let browser = ClientCapabilities::default_browser(true);
        let plan = Plan::negotiate(Some(&mp4_h264_ac3), 200_000_000, 50_000_000, &browser);
        assert!(plan.supported);
        assert_eq!(plan.delivery, Delivery::AudioTranscode);
        assert_ne!(plan.delivery, Delivery::VideoTranscode);
    }

    #[test]
    fn attached_pic_cover_art_stream_is_ignored() {
        let mkv_with_cover = json!({
            "format": { "format_name": "matroska,webm", "duration": "1000.0", "bit_rate": "4000000" },
            "streams": [
                { "index": 0, "codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080 },
                { "index": 1, "codec_type": "audio", "codec_name": "aac", "channels": 2 },
                { "index": 2, "codec_type": "video", "codec_name": "mjpeg", "width": 600, "height": 900, "disposition": { "attached_pic": 1 } }
            ]
        });
        let browser = ClientCapabilities::default_browser(true);
        let plan = Plan::negotiate(Some(&mkv_with_cover), 200_000_000, 50_000_000, &browser);
        assert!(plan.supported);
        assert_eq!(plan.mode, PlaybackMode::DirectStream);
        assert_eq!(plan.delivery, Delivery::Remux);
    }

    #[test]
    fn strict_audio_stream_index_and_ordinal_never_collide() {
        let multi_audio = json!({
            "format": { "format_name": "matroska,webm", "duration": "1000.0", "bit_rate": "4000000" },
            "streams": [
                { "index": 0, "codec_type": "video", "codec_name": "h264", "width": 1920, "height": 1080 },
                { "index": 1, "codec_type": "audio", "codec_name": "aac", "channels": 2 },
                { "index": 2, "codec_type": "audio", "codec_name": "ac3", "channels": 6 }
            ]
        });
        let browser = ClientCapabilities::default_browser(true);
        let by_idx = Plan::negotiate_with_audio_strict(
            Some(&multi_audio),
            200_000_000,
            50_000_000,
            &browser,
            Some(2),
            None,
        );
        assert_eq!(by_idx.audio_stream_index, 2);
        assert_eq!(by_idx.audio_ordinal, 1);

        let by_ord = Plan::negotiate_with_audio_strict(
            Some(&multi_audio),
            200_000_000,
            50_000_000,
            &browser,
            None,
            Some(1),
        );
        assert_eq!(by_ord.audio_stream_index, 2);
        assert_eq!(by_ord.audio_ordinal, 1);

        // Stream index 0 is video, not audio — strict mode must reject it instead of falling back to ordinal 0.
        let bad_idx = Plan::negotiate_with_audio_strict(
            Some(&multi_audio),
            200_000_000,
            50_000_000,
            &browser,
            Some(0),
            None,
        );
        assert!(!bad_idx.supported);
        assert_eq!(bad_idx.reason, "requested_audio_stream_not_found");
    }
}
