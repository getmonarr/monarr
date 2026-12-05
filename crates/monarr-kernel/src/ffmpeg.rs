use monarr_core::config::HwAccelMode;
use monarr_core::{redact_url_secrets, MonarrError, Result};
use std::path::Path;

/// Validate that an HLS playlist or segment filename is strictly a safe single filename
/// matching `^[A-Za-z0-9_.-]+\.(m3u8|ts|m4s)$` without `/`, `\`, `..`, NUL, or leading `.`.
pub fn validate_hls_segment_name(name: &str) -> Result<&str> {
    if name.is_empty()
        || name.contains('/')
        || name.contains('\\')
        || name.contains("..")
        || name.contains('\0')
        || name.starts_with('.')
    {
        return Err(MonarrError::Parse(format!(
            "invalid HLS segment filename: {name}"
        )));
    }

    let Some((stem, ext)) = name.rsplit_once('.') else {
        return Err(MonarrError::Parse(format!(
            "invalid HLS segment filename: {name}"
        )));
    };

    if !matches!(ext, "m3u8" | "ts" | "m4s") {
        return Err(MonarrError::Parse(format!(
            "invalid HLS segment filename: {name}"
        )));
    }

    if stem.is_empty()
        || !stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
    {
        return Err(MonarrError::Parse(format!(
            "invalid HLS segment filename: {name}"
        )));
    }

    Ok(name)
}

/// Boolean convenience wrapper around [`validate_hls_segment_name`].
pub fn is_valid_hls_segment_name(name: &str) -> bool {
    validate_hls_segment_name(name).is_ok()
}

/// Parse an optional string hardware acceleration override (`vaapi`, `qsv`, `nvenc`,
/// `videotoolbox`, `none`), falling back to `fallback` when unset or unrecognized.
pub fn parse_hwaccel_override(raw: Option<&str>, fallback: HwAccelMode) -> HwAccelMode {
    let Some(val) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return fallback;
    };
    match val.to_ascii_lowercase().as_str() {
        "none" | "software" | "cpu" => HwAccelMode::None,
        "vaapi" => HwAccelMode::Vaapi,
        "qsv" | "quicksync" => HwAccelMode::Qsv,
        "nvenc" | "cuda" => HwAccelMode::Nvenc,
        "videotoolbox" | "vt" => HwAccelMode::VideoToolbox,
        _ => fallback,
    }
}

/// Return pre-input `ffmpeg` hardware acceleration flags for `mode`.
pub fn hwaccel_input_args(mode: HwAccelMode) -> Vec<String> {
    match mode {
        HwAccelMode::Vaapi => vec![
            "-hwaccel".into(),
            "vaapi".into(),
            "-vaapi_device".into(),
            "/dev/dri/renderD128".into(),
        ],
        HwAccelMode::Qsv => vec!["-hwaccel".into(), "qsv".into()],
        HwAccelMode::Nvenc => vec!["-hwaccel".into(), "cuda".into()],
        HwAccelMode::VideoToolbox => vec!["-hwaccel".into(), "videotoolbox".into()],
        HwAccelMode::None => Vec::new(),
    }
}

/// Return the H.264 video encoder name for `mode`.
pub fn hwaccel_h264_encoder(mode: HwAccelMode) -> &'static str {
    match mode {
        HwAccelMode::VideoToolbox => "h264_videotoolbox",
        HwAccelMode::Nvenc => "h264_nvenc",
        HwAccelMode::Qsv => "h264_qsv",
        HwAccelMode::Vaapi => "h264_vaapi",
        HwAccelMode::None => "libx264",
    }
}

/// Normalize an audio codec setting (`copy`, `aac`, `ac3`) into a safe `ffmpeg -c:a` value.
pub fn normalize_audio_codec(codec: &str) -> &'static str {
    match codec.trim().to_ascii_lowercase().as_str() {
        "aac" => "aac",
        "ac3" => "ac3",
        _ => "copy",
    }
}

/// Build `ffmpeg` arguments for lossless live MPEG-TS remuxing to stdout (`pipe:1`).
pub fn build_live_remux_args(
    input: &str,
    user_agent: Option<&str>,
    extra_args: &[String],
) -> Vec<String> {
    let mut args = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "warning".into(),
        "-nostdin".into(),
    ];
    if let Some(ua) = user_agent.map(str::trim).filter(|s| !s.is_empty()) {
        args.extend(["-user_agent".into(), ua.to_string()]);
    }
    args.extend([
        "-reconnect".into(),
        "1".into(),
        "-reconnect_streamed".into(),
        "1".into(),
        "-reconnect_delay_max".into(),
        "2".into(),
        "-i".into(),
        input.to_string(),
        "-c".into(),
        "copy".into(),
    ]);
    args.extend(extra_args.iter().cloned());
    args.extend(["-f".into(), "mpegts".into(), "pipe:1".into()]);
    args
}

/// Build `ffmpeg` arguments for live H.264 MPEG-TS transcoding to stdout (`pipe:1`),
/// constrained to `-threads 2` for `--memory=256m` container safety.
pub fn build_live_transcode_ts_args(
    input: &str,
    hw_accel: HwAccelMode,
    audio_codec: &str,
    user_agent: Option<&str>,
    extra_args: &[String],
) -> Vec<String> {
    let mut args = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "warning".into(),
        "-nostdin".into(),
    ];
    args.extend(hwaccel_input_args(hw_accel));
    if let Some(ua) = user_agent.map(str::trim).filter(|s| !s.is_empty()) {
        args.extend(["-user_agent".into(), ua.to_string()]);
    }
    args.extend([
        "-i".into(),
        input.to_string(),
        "-threads".into(),
        "2".into(),
        "-c:v".into(),
        hwaccel_h264_encoder(hw_accel).into(),
    ]);
    if matches!(hw_accel, HwAccelMode::None) {
        args.extend(["-preset".into(), "veryfast".into()]);
    }
    let acodec = normalize_audio_codec(audio_codec);
    args.extend(["-c:a".into(), acodec.into()]);
    if acodec != "copy" {
        args.extend(["-b:a".into(), "128k".into()]);
    }
    args.extend(extra_args.iter().cloned());
    args.extend(["-f".into(), "mpegts".into(), "pipe:1".into()]);
    args
}

/// Build `ffmpeg` arguments for live sliding-window HLS transcoding into `output_m3u8`
/// (bounded to 6 x 4s segments with `delete_segments` so disk stays `<=20 MiB`/channel).
pub fn build_live_transcode_hls_args(
    input: &str,
    output_m3u8: &Path,
    hw_accel: HwAccelMode,
    audio_codec: &str,
    user_agent: Option<&str>,
    extra_args: &[String],
) -> Vec<String> {
    let mut args = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "warning".into(),
        "-nostdin".into(),
        "-y".into(),
    ];
    args.extend(hwaccel_input_args(hw_accel));
    if let Some(ua) = user_agent.map(str::trim).filter(|s| !s.is_empty()) {
        args.extend(["-user_agent".into(), ua.to_string()]);
    }
    args.extend([
        "-i".into(),
        input.to_string(),
        "-threads".into(),
        "2".into(),
        "-c:v".into(),
        hwaccel_h264_encoder(hw_accel).into(),
    ]);
    if matches!(hw_accel, HwAccelMode::None) {
        args.extend(["-preset".into(), "veryfast".into()]);
    }
    let acodec = normalize_audio_codec(audio_codec);
    args.extend(["-c:a".into(), acodec.into()]);
    if acodec != "copy" {
        args.extend(["-b:a".into(), "128k".into()]);
    }
    args.extend(extra_args.iter().cloned());
    args.extend([
        "-f".into(),
        "hls".into(),
        "-hls_time".into(),
        "4".into(),
        "-hls_list_size".into(),
        "6".into(),
        "-hls_flags".into(),
        "delete_segments+append_list".into(),
        output_m3u8.to_string_lossy().to_string(),
    ]);
    args
}

/// Redact any credential-bearing URLs inside an `ffmpeg` argument list before logging.
pub fn redact_ffmpeg_argv(args: &[String]) -> Vec<String> {
    args.iter()
        .map(|arg| {
            let lower = arg.to_ascii_lowercase();
            if lower.starts_with("http://") || lower.starts_with("https://") {
                redact_url_secrets(arg)
            } else {
                arg.clone()
            }
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hls_segment_name_validation_rejects_traversal_and_bad_extensions() {
        assert!(is_valid_hls_segment_name("master.m3u8"));
        assert!(is_valid_hls_segment_name("seg_0001.ts"));
        assert!(is_valid_hls_segment_name("chunk-01.m4s"));

        assert!(!is_valid_hls_segment_name(""));
        assert!(!is_valid_hls_segment_name("../seg.ts"));
        assert!(!is_valid_hls_segment_name("sub/seg.ts"));
        assert!(!is_valid_hls_segment_name("sub\\seg.ts"));
        assert!(!is_valid_hls_segment_name(".hidden.ts"));
        assert!(!is_valid_hls_segment_name("seg\0.ts"));
        assert!(!is_valid_hls_segment_name("seg.mp4"));
        assert!(!is_valid_hls_segment_name("seg.svg"));
    }

    #[test]
    fn hwaccel_and_argv_redaction_work() {
        assert_eq!(hwaccel_h264_encoder(HwAccelMode::Vaapi), "h264_vaapi");
        assert_eq!(
            hwaccel_h264_encoder(HwAccelMode::VideoToolbox),
            "h264_videotoolbox"
        );
        assert_eq!(hwaccel_h264_encoder(HwAccelMode::None), "libx264");
        assert_eq!(
            parse_hwaccel_override(Some("nvenc"), HwAccelMode::None),
            HwAccelMode::Nvenc
        );

        let args = build_live_remux_args(
            "https://iptv.example/live/alice/s3cr3t/100.ts",
            Some("MonarrLive/1.0"),
            &[],
        );
        let safe = redact_ffmpeg_argv(&args);
        let joined = safe.join(" ");
        assert!(!joined.contains("alice"));
        assert!(!joined.contains("s3cr3t"));
        assert!(joined.contains("REDACTED/REDACTED"));
    }
}
