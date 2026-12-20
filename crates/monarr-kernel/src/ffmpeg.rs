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
/// Allowed FFmpeg input protocol for stdin pipe ingestion (`pipe:0`, `-`).
pub const LIVE_PIPE_PROTOCOL_WHITELIST: &str = "pipe";
/// Allowed FFmpeg input protocols for validated `/dev/fd/0` or `fd:0` descriptor ingestion.
pub const LIVE_FD_PROTOCOL_WHITELIST: &str = "file,pipe";

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FfmpegArgKind {
    Bool,
    Bitrate,
    Int { min: i64, max: i64 },
    Fps,
    Codec,
    Preset,
    Tune,
    Profile,
    PixFmt,
    Fflags,
    Flags,
    Movflags,
    MpegtsFlags,
    FpsMode,
    Vsync,
    AvoidNegativeTs,
    Strict,
    CopyTb,
    Level,
    VideoFilter,
    AudioFilter,
}

const ALLOWED_FFMPEG_FLAGS: &[(&str, FfmpegArgKind)] = &[
    // Zero-arity boolean flags (never consume the next token).
    ("-an", FfmpegArgKind::Bool),
    ("-vn", FfmpegArgKind::Bool),
    ("-sn", FfmpegArgKind::Bool),
    ("-dn", FfmpegArgKind::Bool),
    ("-copyts", FfmpegArgKind::Bool),
    ("-start_at_zero", FfmpegArgKind::Bool),
    ("-shortest", FfmpegArgKind::Bool),
    ("-re", FfmpegArgKind::Bool),
    ("-ignore_unknown", FfmpegArgKind::Bool),
    ("-fix_sub_duration", FfmpegArgKind::Bool),
    ("-nobuffer", FfmpegArgKind::Bool),
    // One-arity value flags with strict per-flag grammars.
    ("-b", FfmpegArgKind::Bitrate),
    ("-b:v", FfmpegArgKind::Bitrate),
    ("-b:a", FfmpegArgKind::Bitrate),
    ("-vb", FfmpegArgKind::Bitrate),
    ("-ab", FfmpegArgKind::Bitrate),
    ("-maxrate", FfmpegArgKind::Bitrate),
    ("-maxrate:v", FfmpegArgKind::Bitrate),
    ("-maxrate:a", FfmpegArgKind::Bitrate),
    ("-minrate", FfmpegArgKind::Bitrate),
    ("-minrate:v", FfmpegArgKind::Bitrate),
    ("-minrate:a", FfmpegArgKind::Bitrate),
    ("-bufsize", FfmpegArgKind::Bitrate),
    ("-bufsize:v", FfmpegArgKind::Bitrate),
    ("-bufsize:a", FfmpegArgKind::Bitrate),
    ("-probesize", FfmpegArgKind::Bitrate),
    (
        "-analyzeduration",
        FfmpegArgKind::Int {
            min: 0,
            max: 60_000_000,
        },
    ),
    ("-crf", FfmpegArgKind::Int { min: 0, max: 63 }),
    ("-qp", FfmpegArgKind::Int { min: 0, max: 63 }),
    ("-q", FfmpegArgKind::Int { min: 0, max: 63 }),
    ("-q:v", FfmpegArgKind::Int { min: 0, max: 63 }),
    ("-q:a", FfmpegArgKind::Int { min: 0, max: 63 }),
    ("-qscale", FfmpegArgKind::Int { min: 0, max: 63 }),
    ("-qscale:v", FfmpegArgKind::Int { min: 0, max: 63 }),
    ("-qscale:a", FfmpegArgKind::Int { min: 0, max: 63 }),
    ("-qmin", FfmpegArgKind::Int { min: 0, max: 69 }),
    ("-qmax", FfmpegArgKind::Int { min: 0, max: 69 }),
    (
        "-g",
        FfmpegArgKind::Int {
            min: 0,
            max: 10_000,
        },
    ),
    (
        "-keyint_min",
        FfmpegArgKind::Int {
            min: 0,
            max: 10_000,
        },
    ),
    ("-sc_threshold", FfmpegArgKind::Int { min: 0, max: 1_000 }),
    ("-refs", FfmpegArgKind::Int { min: 0, max: 16 }),
    ("-bf", FfmpegArgKind::Int { min: 0, max: 16 }),
    ("-r", FfmpegArgKind::Fps),
    ("-fps_mode", FfmpegArgKind::FpsMode),
    ("-vsync", FfmpegArgKind::Vsync),
    (
        "-async",
        FfmpegArgKind::Int {
            min: -1,
            max: 10_000,
        },
    ),
    ("-ac", FfmpegArgKind::Int { min: 1, max: 16 }),
    (
        "-ar",
        FfmpegArgKind::Int {
            min: 8_000,
            max: 384_000,
        },
    ),
    ("-threads", FfmpegArgKind::Int { min: 0, max: 16 }),
    (
        "-thread_queue_size",
        FfmpegArgKind::Int { min: 1, max: 8_192 },
    ),
    ("-avoid_negative_ts", FfmpegArgKind::AvoidNegativeTs),
    (
        "-max_muxing_queue_size",
        FfmpegArgKind::Int { min: 1, max: 9_999 },
    ),
    (
        "-max_delay",
        FfmpegArgKind::Int {
            min: -1,
            max: 10_000_000,
        },
    ),
    ("-strict", FfmpegArgKind::Strict),
    ("-copytb", FfmpegArgKind::CopyTb),
    ("-level", FfmpegArgKind::Level),
    ("-level:v", FfmpegArgKind::Level),
    ("-c", FfmpegArgKind::Codec),
    ("-c:v", FfmpegArgKind::Codec),
    ("-c:a", FfmpegArgKind::Codec),
    ("-codec", FfmpegArgKind::Codec),
    ("-codec:v", FfmpegArgKind::Codec),
    ("-codec:a", FfmpegArgKind::Codec),
    ("-vcodec", FfmpegArgKind::Codec),
    ("-acodec", FfmpegArgKind::Codec),
    ("-preset", FfmpegArgKind::Preset),
    ("-tune", FfmpegArgKind::Tune),
    ("-profile", FfmpegArgKind::Profile),
    ("-profile:v", FfmpegArgKind::Profile),
    ("-profile:a", FfmpegArgKind::Profile),
    ("-pix_fmt", FfmpegArgKind::PixFmt),
    ("-fflags", FfmpegArgKind::Fflags),
    ("-flags", FfmpegArgKind::Flags),
    ("-movflags", FfmpegArgKind::Movflags),
    ("-mpegts_flags", FfmpegArgKind::MpegtsFlags),
    ("-vf", FfmpegArgKind::VideoFilter),
    ("-filter:v", FfmpegArgKind::VideoFilter),
    ("-af", FfmpegArgKind::AudioFilter),
    ("-filter:a", FfmpegArgKind::AudioFilter),
];

const ALLOWED_VIDEO_FILTERS: &[&str] = &[
    "scale",
    "scale_vaapi",
    "scale_qsv",
    "scale_cuda",
    "hwupload",
    "format",
    "yadif",
    "bwdif",
    "fps",
    "setpts",
    "setsar",
    "setdar",
    "crop",
    "pad",
    "transpose",
    "hflip",
    "vflip",
    "realtime",
    "eq",
    "hqdn3d",
    "unsharp",
    "colorspace",
];

const ALLOWED_AUDIO_FILTERS: &[&str] = &[
    "aresample",
    "asetpts",
    "volume",
    "acompressor",
    "alimiter",
    "loudnorm",
    "pan",
    "channelmap",
    "aformat",
    "arealtime",
    "dynaudnorm",
    "highpass",
    "lowpass",
    "equalizer",
    "atempo",
];

const ALLOWED_CODECS: &[&str] = &[
    "copy",
    "libx264",
    "libx265",
    "h264_vaapi",
    "h264_qsv",
    "h264_nvenc",
    "h264_videotoolbox",
    "hevc_vaapi",
    "hevc_qsv",
    "hevc_nvenc",
    "hevc_videotoolbox",
    "aac",
    "ac3",
    "eac3",
    "libopus",
    "opus",
    "libmp3lame",
    "mp3",
    "flac",
];

const ALLOWED_PRESETS: &[&str] = &[
    "ultrafast",
    "superfast",
    "veryfast",
    "faster",
    "fast",
    "medium",
    "slow",
    "slower",
    "veryslow",
    "placebo",
    "p1",
    "p2",
    "p3",
    "p4",
    "p5",
    "p6",
    "p7",
    "ll",
    "llhp",
    "llhq",
    "hq",
    "hp",
    "bd",
    "default",
];

const ALLOWED_TUNES: &[&str] = &[
    "film",
    "animation",
    "grain",
    "stillimage",
    "fastdecode",
    "zerolatency",
    "psnr",
    "ssim",
    "hq",
    "ll",
    "ull",
    "lossless",
];

const ALLOWED_PROFILES: &[&str] = &[
    "baseline",
    "main",
    "high",
    "high10",
    "high422",
    "high444",
    "main10",
    "constrained_baseline",
    "aac_low",
    "aac_he",
    "aac_he_v2",
];

const ALLOWED_PIX_FMTS: &[&str] = &[
    "yuv420p",
    "yuv422p",
    "yuv444p",
    "yuv420p10le",
    "nv12",
    "p010le",
    "vaapi",
    "qsv",
    "cuda",
];

const ALLOWED_FFLAGS: &[&str] = &[
    "genpts",
    "nofillin",
    "igndts",
    "ignidx",
    "discardcorrupt",
    "nobuffer",
    "fastseek",
    "sortdts",
    "flush_packets",
    "bitexact",
];

const ALLOWED_FLAGS: &[&str] = &["low_delay", "global_header", "unaligned", "bitexact"];

const ALLOWED_MOVFLAGS: &[&str] = &[
    "frag_keyframe",
    "empty_moov",
    "default_base_moof",
    "faststart",
    "omit_tfhd_offset",
    "isml",
    "separate_moof",
    "negative_cts_offsets",
    "cmaf",
];

const ALLOWED_MPEGTS_FLAGS: &[&str] = &[
    "resend_headers",
    "pat_pmt_at_frames",
    "initial_discontinuity",
    "latm",
];

const REDACTED_FFMPEG_VALUE_FLAGS: &[&str] = &[
    "-headers",
    "-cookies",
    "-http_proxy",
    "-decryption_key",
    "-hls_enc_key",
];

fn lookup_allowed_flag(lower_flag: &str) -> Option<FfmpegArgKind> {
    ALLOWED_FFMPEG_FLAGS
        .iter()
        .find(|(name, _)| *name == lower_flag)
        .map(|(_, kind)| *kind)
}

fn has_control_chars(arg: &str) -> bool {
    arg.is_empty() || arg.bytes().any(|b| b < 0x20 || b == 0x7f)
}

fn is_valid_bitrate(val: &str) -> bool {
    let stripped = val
        .strip_suffix(['k', 'K', 'm', 'M', 'g', 'G'])
        .unwrap_or(val);
    if stripped.is_empty() || stripped.len() > 16 {
        return false;
    }
    let mut seen_dot = false;
    let mut digits = 0usize;
    for b in stripped.bytes() {
        if b.is_ascii_digit() {
            digits += 1;
        } else if b == b'.' && !seen_dot {
            seen_dot = true;
        } else {
            return false;
        }
    }
    digits > 0
}

fn is_valid_fps(val: &str) -> bool {
    if val.is_empty() || val.len() > 20 {
        return false;
    }
    if let Some((num, den)) = val.split_once('/') {
        return !num.is_empty()
            && !den.is_empty()
            && num.bytes().all(|b| b.is_ascii_digit())
            && den.bytes().all(|b| b.is_ascii_digit())
            && den.parse::<u64>().is_ok_and(|d| d > 0);
    }
    let mut seen_dot = false;
    let mut digits = 0usize;
    for b in val.bytes() {
        if b.is_ascii_digit() {
            digits += 1;
        } else if b == b'.' && !seen_dot {
            seen_dot = true;
        } else {
            return false;
        }
    }
    digits > 0 && val.parse::<f64>().is_ok_and(|v| v.is_finite() && v > 0.0)
}

fn is_valid_flag_set(val: &str, allowed: &[&str]) -> bool {
    if val.is_empty() || val.len() > 256 {
        return false;
    }
    let mut count = 0usize;
    let mut rest = val;
    while !rest.is_empty() {
        let trimmed = rest.strip_prefix(['+', '-']).unwrap_or(rest);
        let next_sep = trimmed.find(['+', '-']).unwrap_or(trimmed.len());
        let token = &trimmed[..next_sep];
        if token.is_empty() || !allowed.contains(&token.to_ascii_lowercase().as_str()) {
            return false;
        }
        count += 1;
        rest = &trimmed[next_sep..];
    }
    count > 0
}

fn is_safe_filter_option_key(key: &str) -> bool {
    if key.is_empty() || !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_') {
        return false;
    }
    let kl = key.to_ascii_lowercase();
    ![
        "file", "path", "dir", "url", "cmd", "command", "result", "log", "output", "input",
        "script", "movie", "source", "font", "text", "psfile",
    ]
    .iter()
    .any(|bad| kl.contains(bad))
}

fn is_safe_filter_option_atom(atom: &str) -> bool {
    if atom.is_empty() || atom.len() > 96 {
        return false;
    }
    if atom.contains("..")
        || atom.contains("//")
        || atom.contains('\\')
        || atom.starts_with('/')
        || atom.starts_with('~')
    {
        return false;
    }
    let bytes = atom.as_bytes();
    for (i, &b) in bytes.iter().enumerate() {
        if b == b'/' {
            // Allow rational numbers (e.g. 30000/1001) only when strictly flanked by ASCII digits.
            let prev_digit = i > 0 && bytes[i - 1].is_ascii_digit();
            let next_digit = i + 1 < bytes.len() && bytes[i + 1].is_ascii_digit();
            if !(prev_digit && next_digit) {
                return false;
            }
            continue;
        }
        if !(b.is_ascii_alphanumeric()
            || matches!(b, b'_' | b'.' | b'-' | b'+' | b'*' | b'|' | b'(' | b')'))
        {
            return false;
        }
    }
    true
}

fn is_valid_filtergraph(val: &str, allowed_filters: &[&str]) -> bool {
    if val.is_empty() || val.len() > 512 || has_control_chars(val) {
        return false;
    }
    if val.contains(';')
        || val.contains('\'')
        || val.contains('"')
        || val.contains('`')
        || val.contains('$')
        || val.contains('\\')
        || val.contains('[')
        || val.contains(']')
        || val.contains("://")
    {
        return false;
    }
    let stages: Vec<&str> = val.split(',').collect();
    if stages.is_empty() || stages.len() > 12 {
        return false;
    }
    for stage in stages {
        let stage = stage.trim();
        if stage.is_empty() {
            return false;
        }
        let (name, args_opt) = match stage.split_once('=') {
            Some((n, a)) => (n, Some(a)),
            None => (stage, None),
        };
        if name.is_empty()
            || name
                .bytes()
                .any(|b| !(b.is_ascii_alphanumeric() || b == b'_'))
            || !allowed_filters.contains(&name.to_ascii_lowercase().as_str())
        {
            return false;
        }
        if let Some(args) = args_opt {
            if args.is_empty() || args.contains(' ') || args.contains('\t') {
                return false;
            }
            for opt in args.split(':') {
                if opt.is_empty() {
                    return false;
                }
                if let Some((k, v)) = opt.split_once('=') {
                    if !is_safe_filter_option_key(k) || !is_safe_filter_option_atom(v) {
                        return false;
                    }
                } else if !is_safe_filter_option_atom(opt) {
                    return false;
                }
            }
        }
    }
    true
}

fn is_valid_flag_value(kind: FfmpegArgKind, val: &str) -> bool {
    if has_control_chars(val) {
        return false;
    }
    match kind {
        FfmpegArgKind::Bool => false,
        FfmpegArgKind::Bitrate => is_valid_bitrate(val),
        FfmpegArgKind::Int { min, max } => {
            val.parse::<i64>().is_ok_and(|n| (min..=max).contains(&n))
        }
        FfmpegArgKind::Fps => is_valid_fps(val),
        FfmpegArgKind::Codec => ALLOWED_CODECS.contains(&val.to_ascii_lowercase().as_str()),
        FfmpegArgKind::Preset => ALLOWED_PRESETS.contains(&val.to_ascii_lowercase().as_str()),
        FfmpegArgKind::Tune => ALLOWED_TUNES.contains(&val.to_ascii_lowercase().as_str()),
        FfmpegArgKind::Profile => ALLOWED_PROFILES.contains(&val.to_ascii_lowercase().as_str()),
        FfmpegArgKind::PixFmt => ALLOWED_PIX_FMTS.contains(&val.to_ascii_lowercase().as_str()),
        FfmpegArgKind::Fflags => is_valid_flag_set(val, ALLOWED_FFLAGS),
        FfmpegArgKind::Flags => is_valid_flag_set(val, ALLOWED_FLAGS),
        FfmpegArgKind::Movflags => is_valid_flag_set(val, ALLOWED_MOVFLAGS),
        FfmpegArgKind::MpegtsFlags => is_valid_flag_set(val, ALLOWED_MPEGTS_FLAGS),
        FfmpegArgKind::FpsMode => matches!(
            val.to_ascii_lowercase().as_str(),
            "passthrough" | "cfr" | "vfr" | "drop" | "auto"
        ),
        FfmpegArgKind::Vsync => matches!(
            val.to_ascii_lowercase().as_str(),
            "0" | "1" | "2" | "-1" | "auto" | "passthrough" | "cfr" | "vfr" | "drop"
        ),
        FfmpegArgKind::AvoidNegativeTs => matches!(
            val.to_ascii_lowercase().as_str(),
            "make_zero" | "make_non_negative" | "auto" | "disabled" | "1" | "0" | "-1"
        ),
        FfmpegArgKind::Strict => matches!(
            val.to_ascii_lowercase().as_str(),
            "-2" | "-1"
                | "0"
                | "1"
                | "2"
                | "experimental"
                | "unofficial"
                | "normal"
                | "strict"
                | "very"
        ),
        FfmpegArgKind::CopyTb => matches!(val, "-1" | "0" | "1"),
        FfmpegArgKind::Level => {
            !val.is_empty()
                && val.len() <= 8
                && val.bytes().all(|b| b.is_ascii_digit() || b == b'.')
                && val.bytes().any(|b| b.is_ascii_digit())
        }
        FfmpegArgKind::VideoFilter => is_valid_filtergraph(val, ALLOWED_VIDEO_FILTERS),
        FfmpegArgKind::AudioFilter => is_valid_filtergraph(val, ALLOWED_AUDIO_FILTERS),
    }
}

/// Validate caller-supplied `extra_args` appended to live FFmpeg command templates using a
/// strict flag+arity allowlist and per-flag value grammar. Rejects unknown flags, zero-arity
/// flag smuggling of positional output targets (e.g. `["-vn", "pwn.ts"]`), unallowlisted
/// filters/options, URLs, filesystem paths, and control characters.
pub fn validate_ffmpeg_extra_args(extra_args: &[String]) -> Result<()> {
    let mut expecting: Option<(&str, FfmpegArgKind)> = None;
    for raw in extra_args {
        if has_control_chars(raw) {
            return Err(MonarrError::Policy(
                "forbidden empty or control-character token in ffmpeg extra_args".into(),
            ));
        }
        if let Some((flag_name, kind)) = expecting.take() {
            if !is_valid_flag_value(kind, raw) {
                return Err(MonarrError::Policy(format!(
                    "invalid value for allowlisted ffmpeg flag '{flag_name}' in extra_args"
                )));
            }
            continue;
        }
        if !raw.starts_with('-') {
            return Err(MonarrError::Policy(
                "unexpected positional argument in ffmpeg extra_args".into(),
            ));
        }
        let (flag_part, inline_val) = match raw.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (raw.as_str(), None),
        };
        let lower_flag = flag_part.to_ascii_lowercase();
        let Some(kind) = lookup_allowed_flag(&lower_flag) else {
            return Err(MonarrError::Policy(format!(
                "unallowlisted ffmpeg flag '{lower_flag}' in extra_args"
            )));
        };
        match (kind, inline_val) {
            (FfmpegArgKind::Bool, None) => {}
            (FfmpegArgKind::Bool, Some(_)) => {
                return Err(MonarrError::Policy(format!(
                    "boolean ffmpeg flag '{lower_flag}' does not accept a value in extra_args"
                )));
            }
            (k, Some(val)) => {
                if !is_valid_flag_value(k, val) {
                    return Err(MonarrError::Policy(format!(
                        "invalid inline value for allowlisted ffmpeg flag '{lower_flag}' in extra_args"
                    )));
                }
            }
            (k, None) => {
                expecting = Some((flag_part, k));
            }
        }
    }
    if let Some((flag_name, _)) = expecting {
        return Err(MonarrError::Policy(format!(
            "allowlisted ffmpeg flag '{flag_name}' is missing its value in extra_args"
        )));
    }
    Ok(())
}

fn sanitize_ffmpeg_extra_args(extra_args: &[String]) -> Vec<String> {
    let mut safe = Vec::with_capacity(extra_args.len());
    let mut expecting: Option<FfmpegArgKind> = None;
    for raw in extra_args {
        if has_control_chars(raw) {
            if expecting.take().is_some() {
                safe.pop();
            }
            tracing::warn!("dropped unsafe empty/control token in ffmpeg extra_args");
            continue;
        }
        if let Some(kind) = expecting.take() {
            if is_valid_flag_value(kind, raw) {
                safe.push(raw.clone());
            } else {
                safe.pop();
                tracing::warn!("dropped invalid value for allowlisted ffmpeg flag in extra_args");
            }
            continue;
        }
        if !raw.starts_with('-') {
            tracing::warn!("dropped positional token in ffmpeg extra_args");
            continue;
        }
        let (flag_part, inline_val) = match raw.split_once('=') {
            Some((k, v)) => (k, Some(v)),
            None => (raw.as_str(), None),
        };
        let lower_flag = flag_part.to_ascii_lowercase();
        let Some(kind) = lookup_allowed_flag(&lower_flag) else {
            tracing::warn!(flag = %lower_flag, "dropped unallowlisted ffmpeg flag in extra_args");
            continue;
        };
        match (kind, inline_val) {
            (FfmpegArgKind::Bool, None) => {
                safe.push(raw.clone());
            }
            (FfmpegArgKind::Bool, Some(_)) => {
                tracing::warn!(flag = %lower_flag, "dropped boolean ffmpeg flag with value in extra_args");
            }
            (k, Some(val)) => {
                if is_valid_flag_value(k, val) {
                    safe.push(raw.clone());
                } else {
                    tracing::warn!(flag = %lower_flag, "dropped invalid inline value in extra_args");
                }
            }
            (k, None) => {
                safe.push(raw.clone());
                expecting = Some(k);
            }
        }
    }
    if expecting.is_some() {
        safe.pop();
    }
    safe
}

fn is_valid_pipe_or_fd_target(lower: &str) -> bool {
    lower == "-"
        || lower == "/dev/fd/0"
        || lower == "pipe:"
        || lower
            .strip_prefix("pipe:")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
        || lower
            .strip_prefix("fd:")
            .is_some_and(|rest| !rest.is_empty() && rest.bytes().all(|b| b.is_ascii_digit()))
}

fn is_pipe_input(input: &str) -> bool {
    let lower = input.trim().to_ascii_lowercase();
    is_valid_pipe_or_fd_target(&lower)
}

fn live_input_protocol_whitelist(input: &str) -> &'static str {
    let lower = input.trim().to_ascii_lowercase();
    if lower == "/dev/fd/0" || lower.starts_with("fd:") {
        LIVE_FD_PROTOCOL_WHITELIST
    } else if is_valid_pipe_or_fd_target(&lower) {
        LIVE_PIPE_PROTOCOL_WHITELIST
    } else {
        LIVE_NETWORK_PROTOCOL_WHITELIST
    }
}

fn push_live_input_args(
    args: &mut Vec<String>,
    input: &str,
    user_agent: Option<&str>,
    with_reconnect: bool,
) {
    let whitelist = live_input_protocol_whitelist(input);
    args.extend(["-protocol_whitelist".into(), whitelist.into()]);
    if !is_pipe_input(input) {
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

        // Local stdin pipe input restricts protocol whitelist to `pipe` and omits HTTP reconnect options.
        let pipe_remux = build_live_remux_args("pipe:0", Some("Agent/1.0"), &[]);
        assert!(pipe_remux
            .windows(2)
            .any(|w| w == ["-protocol_whitelist", LIVE_PIPE_PROTOCOL_WHITELIST]));
        assert!(!pipe_remux.iter().any(|a| a == "-reconnect"));
        assert!(!pipe_remux.iter().any(|a| a == "-user_agent"));

        // `/dev/fd/0` and `fd:0` playout inputs allow `file,pipe` instead of network-only protocols.
        for fd_input in ["/dev/fd/0", "fd:0"] {
            let fd_args = build_live_fmp4_args(fd_input, "remux", HwAccelMode::None);
            assert!(
                fd_args
                    .windows(2)
                    .any(|w| w == ["-protocol_whitelist", LIVE_FD_PROTOCOL_WHITELIST]),
                "expected file,pipe whitelist for {fd_input}: {fd_args:?}"
            );
            assert!(!fd_args.iter().any(|a| a == "-reconnect"));
        }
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
            vec!["-vn".into(), "pwn.ts".into()],
            vec!["-an".into(), "http://169.254.169.254/x".into()],
            vec!["-sn".into(), "out.mkv".into()],
            vec!["-vf".into(), "movie = /etc/passwd".into()],
            vec!["-vf".into(), "drawtext=textfile = /etc/passwd".into()],
            vec!["-vf".into(), "metadata=mode=print:file=out.txt".into()],
            vec!["-vf".into(), "frei0r=filter=foo".into()],
            vec!["-vf".into(), "ladspa=f=bar".into()],
            vec!["-vf".into(), "curves=psfile=x.acv".into()],
            vec!["-vf".into(), "vidstabdetect=result=x.trf".into()],
            vec!["-tls_verify".into(), "0".into()],
            vec!["-vstats".into()],
            vec!["-pass".into(), "1".into()],
            vec!["-https_proxy".into(), "http://evil:8080".into()],
            vec!["-lavfi".into(), "nullsrc".into()],
            vec!["-b:v".into()],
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
                    || a.contains("pwn.ts")
                    || a.contains("out.mkv")
                    || a.contains("169.254.169.254")
                    || a.contains("out.txt")
                    || a.contains("frei0r")
                    || a.contains("ladspa")
                    || a.contains("psfile")
                    || a.contains("vidstabdetect")
                    || a == "-filter_complex_script"
                    || a == "-headers"
                    || a == "-safe"
                    || a == "-tls_verify"
                    || a == "-vstats"
                    || a == "-pass"
                    || a == "-https_proxy"
                    || a == "-lavfi"),
                "unsafe token leaked into sanitized argv for {bad:?}: {sanitized:?}"
            );
            assert!(
                sanitized
                    .windows(2)
                    .any(|w| w == ["-protocol_whitelist", LIVE_PIPE_PROTOCOL_WHITELIST]),
                "pipe whitelist missing in sanitized argv: {sanitized:?}"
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
        assert!(pipe_remux
            .windows(2)
            .any(|w| w == ["-protocol_whitelist", LIVE_PIPE_PROTOCOL_WHITELIST]));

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
