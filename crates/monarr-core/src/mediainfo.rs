use serde::{Deserialize, Serialize};

pub const STORAGE_POLICY_KEY: &str = "library.storage.v1";

/// Exact TV and movie resolution requested by the library storage policy.
/// Keep the wire value numeric and reject unsupported choices at deserialization.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(try_from = "u32")]
pub struct StorageResolution(u32);

impl Default for StorageResolution {
    fn default() -> Self {
        Self(720)
    }
}

impl TryFrom<u32> for StorageResolution {
    type Error = String;

    fn try_from(px: u32) -> Result<Self, Self::Error> {
        match px {
            720 | 1080 | 2160 => Ok(Self(px)),
            _ => Err("Target resolution must be 720, 1080 or 2160".into()),
        }
    }
}

impl StorageResolution {
    pub fn px(self) -> u32 {
        self.0
    }

    /// An unidentified original is never evidence of a mismatch.
    pub fn is_mismatch(self, px: u32) -> bool {
        px != 0 && px != self.0
    }
}

fn default_schema_version() -> u32 {
    1
}

/// Canonical probed media stream metadata cached in `media_file_details.mediainfo_json`
/// and shared across `monarr-media`, `monarr-scoring`, `monarr-arr` (Bazarr/Kometa/ytdl-sub).
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
#[serde(default)]
pub struct MediaInfoSummary {
    #[serde(default = "default_schema_version")]
    pub schema_version: u32,
    pub container: Option<String>,
    pub duration_secs: Option<f64>,
    pub video_width: Option<u32>,
    pub video_height: Option<u32>,
    pub video_codec: Option<String>,
    pub video_bit_depth: Option<u8>,
    pub video_fps: Option<f64>,
    pub video_bitrate_bps: Option<u64>,
    /// `"SDR"` or `"HDR"`
    pub video_dynamic_range: Option<String>,
    /// `"SDR" | "HDR10" | "HDR10+" | "DV" | "DV HDR10" | "DV HDR10+" | "HLG" | "PQ"`
    pub video_dynamic_range_type: Option<String>,
    pub audio_codec: Option<String>,
    /// Formatted channel layout such as `"2.0"`, `"5.1"`, `"7.1"`.
    pub audio_channels: Option<String>,
    pub audio_channels_raw: Option<u32>,
    pub audio_atmos: bool,
    pub audio_dts_x: bool,
    pub audio_bitrate_bps: Option<u64>,
    pub audio_sample_rate_hz: Option<u32>,
    pub audio_languages: Vec<String>,
    pub audio_tracks: Vec<MediaAudioTrack>,
    pub subtitle_languages: Vec<String>,
    pub subtitle_tracks: Vec<MediaSubtitleTrack>,
    /// `"native_container" | "native_innertube" | "ffprobe" | "native_pcm" | "native_flac" | "native_opus" | "native_vorbis" | "native_m4a" | "native_mp3" | "yt_dlp" | "container_header"`
    pub probe_source: String,
}

impl Default for MediaInfoSummary {
    fn default() -> Self {
        Self {
            schema_version: 1,
            container: None,
            duration_secs: None,
            video_width: None,
            video_height: None,
            video_codec: None,
            video_bit_depth: None,
            video_fps: None,
            video_bitrate_bps: None,
            video_dynamic_range: None,
            video_dynamic_range_type: None,
            audio_codec: None,
            audio_channels: None,
            audio_channels_raw: None,
            audio_atmos: false,
            audio_dts_x: false,
            audio_bitrate_bps: None,
            audio_sample_rate_hz: None,
            audio_languages: Vec::new(),
            audio_tracks: Vec::new(),
            subtitle_languages: Vec::new(),
            subtitle_tracks: Vec::new(),
            probe_source: String::new(),
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct MediaAudioTrack {
    pub stream_index: u32,
    pub codec: String,
    pub channels: Option<String>,
    pub language: Option<String>,
    pub title: Option<String>,
    pub default: bool,
    pub forced: bool,
    pub atmos: bool,
    pub dts_x: bool,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize, PartialEq, Eq)]
#[serde(default)]
pub struct MediaSubtitleTrack {
    pub stream_index: u32,
    pub codec: String,
    pub language: Option<String>,
    pub title: Option<String>,
    pub default: bool,
    pub forced: bool,
    pub hearing_impaired: bool,
}

/// Deterministic inode/stat fingerprint used as the cache key in `media_file_details`.
pub fn mediainfo_fingerprint(dev: u64, ino: u64, size_bytes: u64, mtime_unix: i64) -> String {
    format!("{dev}:{ino}:{size_bytes}:{mtime_unix}")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mediainfo_summary_roundtrips_and_computes_fingerprint() {
        let summary = MediaInfoSummary {
            video_width: Some(3840),
            video_height: Some(2160),
            video_codec: Some("hevc".to_string()),
            video_dynamic_range: Some("HDR".to_string()),
            video_dynamic_range_type: Some("DV HDR10".to_string()),
            audio_codec: Some("truehd".to_string()),
            audio_channels: Some("7.1".to_string()),
            audio_channels_raw: Some(8),
            audio_atmos: true,
            probe_source: "ffprobe".to_string(),
            ..Default::default()
        };
        let json = serde_json::to_value(&summary).unwrap();
        let decoded: MediaInfoSummary = serde_json::from_value(json).unwrap();
        assert_eq!(decoded, summary);
        assert_eq!(decoded.schema_version, 1);
        assert_eq!(
            mediainfo_fingerprint(42, 9001, 1024 * 1024, 1_700_000_000),
            "42:9001:1048576:1700000000"
        );
    }
}
