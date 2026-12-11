use monarr_core::config::HwAccelMode;
use monarr_core::{redact_embedded_urls, redact_url_secrets, MonarrError, Result};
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

/// Allowed FFmpeg input protocols for live network ingestion (explicitly excluding
/// `file`, `concat`, `subfile`, and other local-filesystem protocols).
pub const LIVE_NETWORK_PROTOCOL_WHITELIST: &str = "http,https,tcp,tls,crypto";

const FORBIDDEN_FFMPEG_VALUE_FLAGS: &[&str] = &[
    "-i",
    "-protocol_whitelist",
    "-protocol_blacklist",
    "-f",
    "-filter_complex_script",
    "-filter_script",
    "-progress",
    "-passlogfile",
    "-vstats_file",
    "-sdp_file",
    "-dump_attachment",
    "-attach",
    "-fpre",
    "-vpre",
    "-apre",
    "-spre",
    "-safe",
    "-allowed_extensions",
    "-allowed_segment_extensions",
    "-headers",
    "-cookies",
    "-user_agent",
    "-http_proxy",
    "-referer",
    "-ca_file",
    "-cert_file",
    "-key_file",
    "-decryption_key",
    "-hls_segment_filename",
    "-hls_key_info_file",
    "-hls_enc_key",
    "-hls_base_url",
    "-var_stream_map",
    "-master_pl_name",
    "-tee",
    "-init_hw_device",
    "-vaapi_device",
];

const FORBIDDEN_FFMPEG_STANDALONE_FLAGS: &[&str] = &["-y", "-n", "-report", "-stdin"];

const FORBIDDEN_FFMPEG_SCHEMES: &[&str] = &[
    "file:", "concat:", "concatf:", "subfile:", "pipe:", "fd:", "cache:", "tee:", "data:", "ftp:",
    "sftp:", "gopher:", "smb:", "mmsh:",
];

const FORBIDDEN_FILTER_TOKENS: &[&str] = &[
    "movie=",
    "amovie=",
    "sendcmd=",
    "asendcmd=",
    "textfile=",
    "fontfile=",
    "filename=",
    "subtitles=",
    "ass=",
    "lut3d=",
];

const REDACTED_FFMPEG_VALUE_FLAGS: &[&str] = &[
    "-headers",
    "-cookies",
    "-http_proxy",
    "-decryption_key",
    "-hls_enc_key",
];

fn normalize_ffmpeg_flag_base(flag: &str) -> (&str, bool) {
    let (lhs, has_eq) = match flag.split_once('=') {
        Some((k, _)) => (k, true),
        None => (flag, false),
    };
    let base = lhs.split_once(':').map_or(lhs, |(b, _)| b);
    (base, has_eq)
}

fn is_forbidden_ffmpeg_value_flag(lower_flag: &str) -> (bool, bool) {
    if lower_flag.starts_with("-/") {
        return (true, !lower_flag.contains('='));
    }
    let (base, has_eq) = normalize_ffmpeg_flag_base(lower_flag);
    let matched = FORBIDDEN_FFMPEG_VALUE_FLAGS.contains(&base);
    (matched, matched && !has_eq)
}

fn has_forbidden_ffmpeg_value_content(arg: &str) -> bool {
    if arg.is_empty() || arg.contains('\0') || arg.contains('\r') || arg.contains('\n') {
        return true;
    }
    let lower = arg.to_ascii_lowercase();
    if FORBIDDEN_FFMPEG_SCHEMES.iter().any(|s| lower.contains(s)) {
        return true;
    }
    if FORBIDDEN_FILTER_TOKENS.iter().any(|t| lower.contains(t)) {
        return true;
    }
    false
}

fn looks_like_filesystem_path(arg: &str) -> bool {
    arg.starts_with('/')
        || arg.starts_with("./")
        || arg.starts_with("../")
        || arg.starts_with('~')
        || arg.contains("..")
        || arg.contains('\\')
}

/// Validate caller-supplied `extra_args` appended to live FFmpeg command templates.
/// Rejects flags that inject additional inputs/outputs, override protocol whitelists or muxer
/// formats, load scripts/options from disk (`-/...`, `-filter_complex_script`, etc.), pass
/// unsafe URL schemes (`file:`, `concat:`, `subfile:`, `pipe:`), or supply filesystem paths.
pub fn validate_ffmpeg_extra_args(extra_args: &[String]) -> Result<()> {
    let mut expecting_value = false;
    for raw in extra_args {
        if has_forbidden_ffmpeg_value_content(raw) {
            return Err(MonarrError::Policy(
                "forbidden control character, protocol, or filter file token in ffmpeg extra_args"
                    .into(),
            ));
        }
        let lower = raw.to_ascii_lowercase();
        if lower.starts_with('-') && lower.len() > 1 && !lower.as_bytes()[1].is_ascii_digit() {
            let (is_forb_val, _) = is_forbidden_ffmpeg_value_flag(&lower);
            let (base, _) = normalize_ffmpeg_flag_base(&lower);
            if is_forb_val || FORBIDDEN_FFMPEG_STANDALONE_FLAGS.contains(&base) {
                return Err(MonarrError::Policy(format!(
                    "forbidden ffmpeg flag '{base}' in extra_args"
                )));
            }
            if let Some((_, rhs)) = raw.split_once('=') {
                if looks_like_filesystem_path(rhs) {
                    return Err(MonarrError::Policy(
                        "filesystem path value forbidden in ffmpeg extra_args".into(),
                    ));
                }
                expecting_value = false;
            } else {
                expecting_value = true;
            }
        } else {
            if !expecting_value {
                return Err(MonarrError::Policy(
                    "unexpected positional argument in ffmpeg extra_args".into(),
                ));
            }
            if looks_like_filesystem_path(raw) {
                return Err(MonarrError::Policy(
                    "filesystem path value forbidden in ffmpeg extra_args".into(),
                ));
            }
            expecting_value = false;
        }
    }
    Ok(())
}

fn sanitize_ffmpeg_extra_args(extra_args: &[String]) -> Vec<String> {
    let mut safe = Vec::with_capacity(extra_args.len());
    let mut skip_next = false;
    let mut prev_was_flag = false;
    for raw in extra_args {
        if skip_next {
            skip_next = false;
            prev_was_flag = false;
            continue;
        }
        if has_forbidden_ffmpeg_value_content(raw) {
            tracing::warn!("dropped unsafe ffmpeg extra_arg token (protocol/filter/control)");
            prev_was_flag = false;
            continue;
        }
        let lower = raw.to_ascii_lowercase();
        if lower.starts_with('-') && lower.len() > 1 && !lower.as_bytes()[1].is_ascii_digit() {
            let (is_forb_val, takes_next) = is_forbidden_ffmpeg_value_flag(&lower);
            let (base, _) = normalize_ffmpeg_flag_base(&lower);
            if is_forb_val {
                tracing::warn!(flag = base, "dropped forbidden ffmpeg flag in extra_args");
                skip_next = takes_next;
                prev_was_flag = false;
                continue;
            }
            if FORBIDDEN_FFMPEG_STANDALONE_FLAGS.contains(&base) {
                tracing::warn!(flag = base, "dropped forbidden ffmpeg flag in extra_args");
                prev_was_flag = false;
                continue;
            }
            if let Some((_, rhs)) = raw.split_once('=') {
                if looks_like_filesystem_path(rhs) {
                    tracing::warn!(flag = base, "dropped ffmpeg extra_arg with filesystem path");
                    prev_was_flag = false;
                    continue;
                }
                safe.push(raw.clone());
                prev_was_flag = false;
            } else {
                safe.push(raw.clone());
                prev_was_flag = true;
            }
        } else if prev_was_flag && !looks_like_filesystem_path(raw) {
            safe.push(raw.clone());
            prev_was_flag = false;
        } else {
            if prev_was_flag {
                // Pop the orphaned flag whose path-like value was dropped.
                safe.pop();
            }
            tracing::warn!("dropped positional or path-like token in ffmpeg extra_args");
            prev_was_flag = false;
        }
    }
    safe
}

fn is_pipe_input(input: &str) -> bool {
    let lower = input.trim().to_ascii_lowercase();
    lower == "-" || lower.starts_with("pipe:")
}

fn push_live_input_args(
    args: &mut Vec<String>,
    input: &str,
    user_agent: Option<&str>,
    with_reconnect: bool,
) {
    if !is_pipe_input(input) {
        args.extend([
            "-protocol_whitelist".into(),
            LIVE_NETWORK_PROTOCOL_WHITELIST.into(),
        ]);
        if let Some(ua) = user_agent.map(str::trim).filter(|s| !s.is_empty()) {
            args.extend(["-user_agent".into(), ua.to_string()]);
        }
        if with_reconnect {
            args.extend([
                "-reconnect".into(),
                "1".into(),
                "-reconnect_streamed".into(),
                "1".into(),
                "-reconnect_delay_max".into(),
                "2".into(),
            ]);
        }
    }
    args.extend(["-i".into(), input.to_string()]);
}

/// Fallibly build `ffmpeg` arguments for lossless live MPEG-TS remuxing to stdout (`pipe:1`),
/// failing closed when `extra_args` contains any forbidden flag or file/protocol injection.
pub fn try_build_live_remux_args(
    input: &str,
    user_agent: Option<&str>,
    extra_args: &[String],
) -> Result<Vec<String>> {
    validate_ffmpeg_extra_args(extra_args)?;
    Ok(build_live_remux_args(input, user_agent, extra_args))
}

/// Build `ffmpeg` arguments for lossless live MPEG-TS remuxing to stdout (`pipe:1`),
/// stripping any forbidden flags from `extra_args` defensively.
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
    push_live_input_args(&mut args, input, user_agent, true);
    args.extend(["-c".into(), "copy".into()]);
    args.extend(sanitize_ffmpeg_extra_args(extra_args));
    args.extend(["-f".into(), "mpegts".into(), "pipe:1".into()]);
    args
}

/// Fallibly build `ffmpeg` arguments for live H.264 MPEG-TS transcoding to stdout (`pipe:1`).
pub fn try_build_live_transcode_ts_args(
    input: &str,
    hw_accel: HwAccelMode,
    audio_codec: &str,
    user_agent: Option<&str>,
    extra_args: &[String],
) -> Result<Vec<String>> {
    validate_ffmpeg_extra_args(extra_args)?;
    Ok(build_live_transcode_ts_args(
        input,
        hw_accel,
        audio_codec,
        user_agent,
        extra_args,
    ))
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
    push_live_input_args(&mut args, input, user_agent, false);
    args.extend([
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
    args.extend(sanitize_ffmpeg_extra_args(extra_args));
    args.extend(["-f".into(), "mpegts".into(), "pipe:1".into()]);
    args
}

/// Fallibly build `ffmpeg` arguments for live sliding-window HLS transcoding into `output_m3u8`.
pub fn try_build_live_transcode_hls_args(
    input: &str,
    output_m3u8: &Path,
    hw_accel: HwAccelMode,
    audio_codec: &str,
    user_agent: Option<&str>,
    extra_args: &[String],
) -> Result<Vec<String>> {
    validate_ffmpeg_extra_args(extra_args)?;
    Ok(build_live_transcode_hls_args(
        input,
        output_m3u8,
        hw_accel,
        audio_codec,
        user_agent,
        extra_args,
    ))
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
    push_live_input_args(&mut args, input, user_agent, false);
    args.extend([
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
    args.extend(sanitize_ffmpeg_extra_args(extra_args));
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

/// Build `ffmpeg` arguments for browser-compatible fragmented MP4 (`fMP4`) live/VOD streaming
/// to stdout (`pipe:1`). `"transcode"` re-encodes video to H.264 (`-threads 2`), while `"remux"`
/// copies the video bitstream and transcodes audio to stereo AAC.
pub fn build_live_fmp4_args(input: &str, mode: &str, hw_accel: HwAccelMode) -> Vec<String> {
    let mut args = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-nostdin".into(),
    ];
    let is_transcode = mode.trim().eq_ignore_ascii_case("transcode");
    if is_transcode {
        args.extend(hwaccel_input_args(hw_accel));
    } else {
        args.extend(["-fflags".into(), "+genpts+discardcorrupt".into()]);
    }
    push_live_input_args(&mut args, input, None, false);
    args.extend([
        "-map".into(),
        "0:v:0".into(),
        "-map".into(),
        "0:a:0?".into(),
    ]);
    if is_transcode {
        args.extend([
            "-threads".into(),
            "2".into(),
            "-c:v".into(),
            hwaccel_h264_encoder(hw_accel).into(),
        ]);
        if matches!(hw_accel, HwAccelMode::None) {
            args.extend([
                "-preset".into(),
                "veryfast".into(),
                "-tune".into(),
                "zerolatency".into(),
            ]);
        }
        args.extend(["-pix_fmt".into(), "yuv420p".into()]);
    } else {
        args.extend(["-c:v".into(), "copy".into()]);
    }
    args.extend([
        "-c:a".into(),
        "aac".into(),
        "-ac".into(),
        "2".into(),
        "-b:a".into(),
        "128k".into(),
        "-movflags".into(),
        "frag_keyframe+empty_moov+default_base_moof".into(),
        "-f".into(),
        "mp4".into(),
        "pipe:1".into(),
    ]);
    args
}

/// Build `ffmpeg` arguments for lossless DVR `.ts` -> `.mkv`/`.mp4` container remuxing.
pub fn build_dvr_remux_args(input_ts: &Path, output_path: &Path) -> Vec<String> {
    let mut args = vec![
        "-hide_banner".into(),
        "-loglevel".into(),
        "error".into(),
        "-nostdin".into(),
        "-y".into(),
        "-fflags".into(),
        "+genpts".into(),
        "-i".into(),
        input_ts.to_string_lossy().to_string(),
        "-map".into(),
        "0".into(),
        "-c".into(),
        "copy".into(),
    ];
    if output_path
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("mp4"))
    {
        args.extend(["-movflags".into(), "+faststart".into()]);
    }
    args.push(output_path.to_string_lossy().to_string());
    args
}

/// Redact credential-bearing URLs (`http(s)://`, `rtsp(s)://`, `rtmp(s)://`, `udp://`,
/// `socks5(h)://`) and sensitive option values (`-headers`, `-cookies`, `-http_proxy`,
/// `-decryption_key`, `-hls_enc_key`) inside an `ffmpeg` argument list before logging.
pub fn redact_ffmpeg_argv(args: &[String]) -> Vec<String> {
    let mut out = Vec::with_capacity(args.len());
    let mut redact_next = false;
    for arg in args {
        if redact_next {
            out.push("[REDACTED]".to_string());
            redact_next = false;
            continue;
        }
        let lower = arg.to_ascii_lowercase();
        if let Some((flag, _)) = arg.split_once('=') {
            let flag_lower = flag.to_ascii_lowercase();
            if REDACTED_FFMPEG_VALUE_FLAGS.contains(&flag_lower.as_str()) {
                out.push(format!("{flag}=[REDACTED]"));
                continue;
            }
        }
        if REDACTED_FFMPEG_VALUE_FLAGS.contains(&lower.as_str()) {
            out.push(arg.clone());
            redact_next = true;
            continue;
        }
        if lower.starts_with("http://")
            || lower.starts_with("https://")
            || lower.starts_with("rtsp://")
            || lower.starts_with("rtsps://")
            || lower.starts_with("rtmp://")
            || lower.starts_with("rtmps://")
            || lower.starts_with("udp://")
            || lower.starts_with("socks5://")
            || lower.starts_with("socks5h://")
        {
            out.push(redact_url_secrets(arg));
        } else if arg.contains("://") {
            out.push(redact_embedded_urls(arg));
        } else {
            out.push(arg.clone());
        }
    }
    out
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

    #[test]
    fn live_ffmpeg_args_enforce_network_protocol_whitelist() {
        let out_m3u8 = Path::new("/tmp/live/master.m3u8");
        let remux = build_live_remux_args("https://iptv.example/live/stream.ts", None, &[]);
        let ts = build_live_transcode_ts_args(
            "http://iptv.example/live/stream.m3u8",
            HwAccelMode::None,
            "aac",
            None,
            &[],
        );
        let hls = build_live_transcode_hls_args(
            "https://iptv.example/live/stream.m3u8",
            out_m3u8,
            HwAccelMode::None,
            "copy",
            None,
            &[],
        );

        for args in [&remux, &ts, &hls] {
            let wl_pos = args
                .iter()
                .position(|a| a == "-protocol_whitelist")
                .expect("missing -protocol_whitelist");
            let input_pos = args.iter().position(|a| a == "-i").expect("missing -i");
            assert!(
                wl_pos < input_pos,
                "-protocol_whitelist must precede -i: {args:?}"
            );
            let wl = args[wl_pos + 1].as_str();
            assert_eq!(wl, LIVE_NETWORK_PROTOCOL_WHITELIST);
            for forbidden in ["file", "concat", "subfile"] {
                assert!(
                    !wl.split(',').any(|p| p == forbidden),
                    "protocol whitelist must exclude {forbidden}: {wl}"
                );
            }
        }

        // Local stdin pipe input omits network protocol whitelist and HTTP reconnect options.
        let pipe_remux = build_live_remux_args("pipe:0", Some("Agent/1.0"), &[]);
        assert!(!pipe_remux.iter().any(|a| a == "-protocol_whitelist"));
        assert!(!pipe_remux.iter().any(|a| a == "-reconnect"));
    }

    #[test]
    fn ffmpeg_extra_args_blocks_injection_and_argv_redacts_headers_and_stream_urls() {
        // Benign encoding flags pass validation and are preserved.
        let good = vec![
            "-b:v".into(),
            "4000k".into(),
            "-maxrate".into(),
            "5000k".into(),
            "-vf".into(),
            "scale=1280:-2".into(),
            "-an".into(),
        ];
        assert!(validate_ffmpeg_extra_args(&good).is_ok());
        let built =
            try_build_live_transcode_ts_args("pipe:0", HwAccelMode::None, "copy", None, &good)
                .unwrap();
        assert!(built.windows(2).any(|w| w == ["-b:v", "4000k"]));
        assert!(built.windows(2).any(|w| w == ["-vf", "scale=1280:-2"]));

        // Dangerous injection payloads fail validate_ffmpeg_extra_args and are stripped by build_live_*.
        for bad in [
            vec!["-protocol_whitelist".into(), "file,http".into()],
            vec!["-i".into(), "/etc/passwd".into()],
            vec!["-f".into(), "rawvideo".into()],
            vec!["-filter_complex_script".into(), "evil.txt".into()],
            vec!["-filter_script:v".into(), "evil.txt".into()],
            vec!["-/vf".into(), "evil.txt".into()],
            vec!["-vf".into(), "movie=/etc/passwd".into()],
            vec!["-headers".into(), "Authorization: Bearer tok".into()],
            vec!["-safe".into(), "0".into()],
            vec!["/tmp/overwrite.ts".into()],
            vec!["-metadata".into(), "title=file:/etc/passwd".into()],
        ] {
            assert!(
                validate_ffmpeg_extra_args(&bad).is_err(),
                "expected forbidden extra_args rejection for {bad:?}"
            );
            let sanitized = build_live_remux_args("pipe:0", None, &bad);
            assert!(
                !sanitized.iter().any(|a| a.contains("passwd")
                    || a.contains("evil.txt")
                    || a.contains("overwrite.ts")
                    || a == "-protocol_whitelist"
                    || a == "-filter_complex_script"
                    || a == "-headers"
                    || a == "-safe"),
                "unsafe token leaked into sanitized argv for {bad:?}: {sanitized:?}"
            );
        }

        // redact_ffmpeg_argv scrubs -headers, -cookies, rtsp://, rtmp://, http(s):// creds.
        let sensitive = vec![
            "-headers".into(),
            "Authorization: Bearer super_secret_jwt\r\n".into(),
            "-cookies=session=deadbeef".into(),
            "-i".into(),
            "rtsp://camuser:campass@10.0.0.5:554/stream1".into(),
            "rtmp://pub:streamkey99@ingest.example/live/1".into(),
            "https://iptv.example/stream.ts?token=tok_secret_1".into(),
        ];
        let redacted = redact_ffmpeg_argv(&sensitive).join(" ");
        for leak in [
            "super_secret_jwt",
            "deadbeef",
            "camuser",
            "campass",
            "pub",
            "streamkey99",
            "tok_secret_1",
        ] {
            assert!(
                !redacted.contains(leak),
                "expected '{leak}' to be redacted in: {redacted}"
            );
        }
        assert!(redacted.contains("-headers [REDACTED]"));
        assert!(redacted.contains("-cookies=[REDACTED]"));
    }

    #[test]
    fn fmp4_and_dvr_remux_args_preserve_protocol_whitelist_and_flags() {
        let pipe_remux = build_live_fmp4_args("pipe:0", "remux", HwAccelMode::None);
        assert!(pipe_remux.windows(2).any(|w| w == ["-c:v", "copy"]));
        assert!(pipe_remux.windows(2).any(|w| w == ["-f", "mp4"]));
        assert!(!pipe_remux.iter().any(|a| a == "-protocol_whitelist"));

        let net_trans = build_live_fmp4_args(
            "https://example.test/vod.mkv",
            "transcode",
            HwAccelMode::None,
        );
        assert!(net_trans
            .windows(2)
            .any(|w| w == ["-protocol_whitelist", LIVE_NETWORK_PROTOCOL_WHITELIST]));
        assert!(net_trans.windows(2).any(|w| w == ["-c:v", "libx264"]));

        let dvr_mkv = build_dvr_remux_args(Path::new("/tmp/a.ts"), Path::new("/tmp/a.mkv"));
        assert!(dvr_mkv.windows(2).any(|w| w == ["-c", "copy"]));
        assert!(!dvr_mkv.iter().any(|a| a == "+faststart"));

        let dvr_mp4 = build_dvr_remux_args(Path::new("/tmp/a.ts"), Path::new("/tmp/a.mp4"));
        assert!(dvr_mp4.windows(2).any(|w| w == ["-movflags", "+faststart"]));
    }
}
