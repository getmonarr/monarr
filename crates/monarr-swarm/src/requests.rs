//! Headless escrowed `SwarmRequest` service backed by `swarm.db`,
//! `monarr-probe` JSON [`QualityContract`] verification, local-library Bounty
//! Hunter matching, `72h >= 95%` PoS Hold settlement, `90d` auto-refund, and
//! `2-of-3` cross-subtree/cross-subnet dispute arbitration.
//!
//! All ledger mutations reuse `monarr-swarm-econ::requests` and
//! `monarr-swarm-econ::ledger` inside a single `BEGIN IMMEDIATE` SQLite
//! transaction alongside `swarm_requests` updates so `SUM(delta_mbp) == 0`
//! holds atomically even across crashes.

use std::collections::{BTreeMap, BTreeSet};

use chrono::{DateTime, TimeZone, Utc};
use monarr_core::{MonarrError, Result};
use monarr_swarm_econ::ledger::{AccountId, Ledger, LedgerTx, TxKind};
use monarr_swarm_econ::requests::{
    ArbitratorCandidate, RequestPledge, RequestState, SettleOutcome, SwarmRequest,
    ARBITRATOR_STIPEND_MBP, ARBITRATOR_WEEKLY_CAP_MBP, MIN_COFUND_MBP, MIN_REQUEST_MBP,
    REQUEST_EXPIRY_SECS, REQUEST_HOLD_SECS,
};
use monarr_swarm_econ::{EconError, MemberId, SubnetPrefix, SECS_PER_DAY};
use rusqlite::{params, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use serde_json::Value;

use crate::db::SwarmDb;

/// Opening fence delimiter wrapping untrusted peer-authored text.
pub const UNTRUSTED_DATA_OPEN: &str = "<<<UNTRUSTED_DATA>>>";
/// Closing fence delimiter wrapping untrusted peer-authored text.
pub const UNTRUSTED_DATA_CLOSE: &str = "<<</UNTRUSTED_DATA>>>";

/// Maximum characters preserved inside a fenced untrusted peer note.
pub const MAX_UNTRUSTED_NOTE_CHARS: usize = 2_048;

/// Executable / script extensions blocked unconditionally when `no_executable_files = true`.
const BLOCKED_EXEC_EXTENSIONS: &[&str] = &[
    "exe", "bat", "cmd", "com", "msi", "msp", "scr", "pif", "hta", "reg", "lnk", "ps1", "psm1",
    "psd1", "vbs", "vbe", "js", "jse", "mjs", "cjs", "wsf", "wsh", "sh", "bash", "zsh", "fish",
    "csh", "ksh", "py", "pl", "rb", "jar", "app", "appimage", "dmg", "pkg", "deb", "rpm", "elf",
    "dll", "so", "dylib", "sys", "drv",
];

/// Re-encode encoder tags rejected when `QualityContract::no_reencode = true`.
const REENCODE_MARKERS: &[&str] = &[
    "handbrake",
    "libx264",
    "libx265",
    "x264",
    "x265",
    "svt-av1",
    "svtav1",
    "libaom",
    "ffmpeg",
    "lavf",
    "reencode",
    "re-encode",
    "transcode",
];

/// Wrap untrusted peer-authored notes/strings inside an unambiguous fence,
/// stripping control characters and neutralizing embedded delimiter sequences.
pub fn fence_untrusted_text(raw: &str, max_chars: usize) -> String {
    let limit = max_chars.min(MAX_UNTRUSTED_NOTE_CHARS);
    let mut cleaned = String::with_capacity(raw.len().min(limit));
    let mut count = 0usize;
    for ch in raw.chars() {
        if count >= limit {
            break;
        }
        if ch.is_control() {
            if matches!(ch, '\n' | '\r' | '\t') {
                cleaned.push(' ');
                count += 1;
            }
        } else {
            cleaned.push(ch);
            count += 1;
        }
    }
    let neutralized = cleaned
        .replace(UNTRUSTED_DATA_OPEN, "[untrusted-open]")
        .replace(UNTRUSTED_DATA_CLOSE, "[untrusted-close]")
        .replace("<<<", "[lt3]")
        .replace(">>>", "[gt3]");
    format!(
        "{UNTRUSTED_DATA_OPEN}\n{}\n{UNTRUSTED_DATA_CLOSE}",
        neutralized.trim()
    )
}

/// HDR format requirement checked deterministically against `monarr-probe` / `ffprobe` JSON.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum HdrRequirement {
    Sdr,
    AnyHdr,
    Hdr10,
    Hdr10Plus,
    DolbyVision,
    Hlg,
}

/// Deterministic media quality contract matched against `monarr-probe` JSON output.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct QualityContract {
    #[serde(default)]
    pub min_height: Option<u32>,
    #[serde(default)]
    pub max_height: Option<u32>,
    #[serde(default)]
    pub min_width: Option<u32>,
    #[serde(default)]
    pub allowed_video_codecs: Vec<String>,
    #[serde(default)]
    pub required_hdr: Option<HdrRequirement>,
    #[serde(default)]
    pub allowed_audio_codecs: Vec<String>,
    #[serde(default)]
    pub min_audio_channels: Option<u8>,
    #[serde(default)]
    pub allowed_containers: Vec<String>,
    #[serde(default)]
    pub required_subtitle_langs: Vec<String>,
    #[serde(default)]
    pub min_bytes: Option<u64>,
    #[serde(default)]
    pub max_bytes: Option<u64>,
    #[serde(default)]
    pub no_reencode: bool,
    #[serde(default = "default_true")]
    pub no_executable_files: bool,
}

fn default_true() -> bool {
    true
}

impl Default for QualityContract {
    fn default() -> Self {
        Self {
            min_height: None,
            max_height: None,
            min_width: None,
            allowed_video_codecs: Vec::new(),
            required_hdr: None,
            allowed_audio_codecs: Vec::new(),
            min_audio_channels: None,
            allowed_containers: Vec::new(),
            required_subtitle_langs: Vec::new(),
            min_bytes: None,
            max_bytes: None,
            no_reencode: false,
            no_executable_files: true,
        }
    }
}

/// Deterministic result of verifying a candidate release against a [`QualityContract`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ContractCheckResult {
    pub passed: bool,
    pub reasons: Vec<String>,
}

impl QualityContract {
    /// Verify `monarr-probe` / `ffprobe` JSON metadata, total byte size, and file list.
    ///
    /// Fails closed on malformed JSON, missing `streams`, empty size, or executable files.
    pub fn verify_probe(
        &self,
        probe_json: &Value,
        total_bytes: u64,
        file_names: &[String],
    ) -> ContractCheckResult {
        let mut reasons = Vec::new();

        if total_bytes == 0 {
            reasons.push("total_bytes must be > 0".to_string());
        }
        if let Some(min_b) = self.min_bytes {
            if total_bytes < min_b {
                reasons.push(format!("total_bytes {total_bytes} < min_bytes {min_b}"));
            }
        }
        if let Some(max_b) = self.max_bytes {
            if total_bytes > max_b {
                reasons.push(format!("total_bytes {total_bytes} > max_bytes {max_b}"));
            }
        }

        if self.no_executable_files {
            for name in file_names {
                if is_blocked_executable_name(name) {
                    reasons.push(format!("blocked executable/script file: '{name}'"));
                }
            }
        }

        let Some(root) = probe_json.as_object() else {
            reasons.push("probe JSON root must be an object".to_string());
            return ContractCheckResult {
                passed: false,
                reasons,
            };
        };

        let streams = match root.get("streams").and_then(Value::as_array) {
            Some(s) if !s.is_empty() => s,
            _ => {
                reasons.push("probe JSON missing non-empty streams array".to_string());
                return ContractCheckResult {
                    passed: false,
                    reasons,
                };
            }
        };

        let format_obj = root.get("format").and_then(Value::as_object);
        let format_name = format_obj
            .and_then(|f| f.get("format_name"))
            .and_then(Value::as_str)
            .unwrap_or("");

        if !self.allowed_containers.is_empty() {
            let detected: BTreeSet<String> = format_name
                .split(',')
                .map(normalize_container)
                .filter(|s| !s.is_empty())
                .collect();
            let allowed: BTreeSet<String> = self
                .allowed_containers
                .iter()
                .map(|s| normalize_container(s))
                .collect();
            if detected.is_disjoint(&allowed) {
                reasons.push(format!(
                    "container '{format_name}' not in allowed_containers {:?}",
                    self.allowed_containers
                ));
            }
        }

        let video_stream = streams.iter().find(|s| {
            s.get("codec_type")
                .and_then(Value::as_str)
                .is_some_and(|t| t.eq_ignore_ascii_case("video"))
        });
        let audio_streams: Vec<&Value> = streams
            .iter()
            .filter(|s| {
                s.get("codec_type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.eq_ignore_ascii_case("audio"))
            })
            .collect();
        let subtitle_langs: BTreeSet<String> = streams
            .iter()
            .filter(|s| {
                s.get("codec_type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.eq_ignore_ascii_case("subtitle"))
            })
            .filter_map(|s| {
                s.get("tags")
                    .and_then(|t| t.get("language"))
                    .and_then(Value::as_str)
                    .map(normalize_lang)
            })
            .filter(|s| !s.is_empty())
            .collect();

        let needs_video = self.min_height.is_some()
            || self.max_height.is_some()
            || self.min_width.is_some()
            || !self.allowed_video_codecs.is_empty()
            || self.required_hdr.is_some();

        if needs_video {
            let Some(vs) = video_stream else {
                reasons.push("missing video stream required by contract".to_string());
                return ContractCheckResult {
                    passed: false,
                    reasons,
                };
            };
            let width = vs.get("width").and_then(Value::as_u64).unwrap_or(0) as u32;
            let height = vs.get("height").and_then(Value::as_u64).unwrap_or(0) as u32;
            if let Some(min_h) = self.min_height {
                if height < min_h {
                    reasons.push(format!("video height {height} < min_height {min_h}"));
                }
            }
            if let Some(max_h) = self.max_height {
                if height > max_h {
                    reasons.push(format!("video height {height} > max_height {max_h}"));
                }
            }
            if let Some(min_w) = self.min_width {
                if width < min_w {
                    reasons.push(format!("video width {width} < min_width {min_w}"));
                }
            }
            if !self.allowed_video_codecs.is_empty() {
                let raw_vc = vs.get("codec_name").and_then(Value::as_str).unwrap_or("");
                let norm_vc = normalize_video_codec(raw_vc);
                let ok = self
                    .allowed_video_codecs
                    .iter()
                    .any(|c| normalize_video_codec(c) == norm_vc);
                if !ok {
                    reasons.push(format!(
                        "video codec '{raw_vc}' not in allowed_video_codecs {:?}",
                        self.allowed_video_codecs
                    ));
                }
            }
            if let Some(req_hdr) = self.required_hdr {
                let detected_hdr = detect_hdr_tags(vs);
                if !hdr_satisfies(req_hdr, &detected_hdr) {
                    reasons.push(format!(
                        "HDR requirement {req_hdr:?} not satisfied (detected: {detected_hdr:?})"
                    ));
                }
            }
        }

        if !self.allowed_audio_codecs.is_empty() || self.min_audio_channels.is_some() {
            if audio_streams.is_empty() {
                reasons.push("missing audio stream required by contract".to_string());
            } else {
                let allowed_ac: BTreeSet<String> = self
                    .allowed_audio_codecs
                    .iter()
                    .map(|c| normalize_audio_codec(c))
                    .collect();
                let min_ch = self.min_audio_channels.unwrap_or(0);
                let matched_any = audio_streams.iter().any(|as_val| {
                    let codec_ok = if allowed_ac.is_empty() {
                        true
                    } else {
                        let raw = as_val
                            .get("codec_name")
                            .and_then(Value::as_str)
                            .unwrap_or("");
                        allowed_ac.contains(&normalize_audio_codec(raw))
                    };
                    let ch = as_val.get("channels").and_then(Value::as_u64).unwrap_or(0) as u8;
                    codec_ok && ch >= min_ch
                });
                if !matched_any {
                    reasons.push(format!(
                        "no audio stream matched codecs {:?} and min_channels {min_ch}",
                        self.allowed_audio_codecs
                    ));
                }
            }
        }

        for lang in &self.required_subtitle_langs {
            let norm = normalize_lang(lang);
            if !subtitle_langs.contains(&norm) {
                reasons.push(format!(
                    "missing required subtitle language '{lang}' (present: {subtitle_langs:?})"
                ));
            }
        }

        if self.no_reencode {
            if let Some(marker) = detect_reencode_marker(format_obj, video_stream, file_names) {
                reasons.push(format!("no_reencode violated by marker '{marker}'"));
            }
        }

        ContractCheckResult {
            passed: reasons.is_empty(),
            reasons,
        }
    }
}

/// Returns `true` for executable/script extensions or unsafe control-char/traversal names.
pub(crate) fn is_blocked_executable_name(name: &str) -> bool {
    let trimmed = name.trim_end_matches([' ', '.']);
    if trimmed.is_empty() || name.contains('\0') || name.chars().any(char::is_control) {
        return true;
    }
    let ext = trimmed
        .rsplit_once('.')
        .map(|(_, e)| e.to_ascii_lowercase())
        .unwrap_or_default();
    BLOCKED_EXEC_EXTENSIONS.contains(&ext.as_str())
}

pub(crate) fn normalize_container(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "mkv" | "matroska" => "matroska".to_string(),
        "mp4" | "m4v" | "mov" | "isom" => "mp4".to_string(),
        "webm" => "webm".to_string(),
        "flac" => "flac".to_string(),
        "wav" | "wave" | "rf64" => "wav".to_string(),
        "ogg" | "ogv" | "opus" => "ogg".to_string(),
        "mp3" => "mp3".to_string(),
        other => other.to_string(),
    }
}

pub(crate) fn normalize_video_codec(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "hevc" | "h265" | "h.265" | "x265" | "hev1" | "hvc1" => "hevc".to_string(),
        "h264" | "h.264" | "avc" | "avc1" | "x264" => "h264".to_string(),
        "av1" | "av01" | "libaom-av1" | "svt-av1" => "av1".to_string(),
        "vc1" | "vc-1" | "wvc1" => "vc1".to_string(),
        "mpeg2" | "mpeg2video" => "mpeg2".to_string(),
        "vp9" | "vp09" => "vp9".to_string(),
        other => other.to_string(),
    }
}

pub(crate) fn normalize_audio_codec(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "truehd" | "mlp" => "truehd".to_string(),
        "eac3" | "e-ac-3" | "dd+" | "ddp" => "eac3".to_string(),
        "ac3" | "ac-3" | "dd" => "ac3".to_string(),
        "dts-hd" | "dtshd" | "dts-hd ma" | "dca_hd" => "dtshd".to_string(),
        "dts" | "dca" => "dts".to_string(),
        "flac" => "flac".to_string(),
        "aac" => "aac".to_string(),
        "opus" => "opus".to_string(),
        "pcm" | "lpcm" | "pcm_s16le" | "pcm_s24le" | "pcm_s32le" => "pcm".to_string(),
        other => other.to_string(),
    }
}

fn normalize_lang(raw: &str) -> String {
    match raw.trim().to_ascii_lowercase().as_str() {
        "en" | "eng" => "eng".to_string(),
        "es" | "spa" => "spa".to_string(),
        "fr" | "fra" | "fre" => "fra".to_string(),
        "de" | "deu" | "ger" => "deu".to_string(),
        "it" | "ita" => "ita".to_string(),
        "pt" | "por" => "por".to_string(),
        "ja" | "jpn" => "jpn".to_string(),
        "ko" | "kor" => "kor".to_string(),
        "zh" | "zho" | "chi" => "zho".to_string(),
        "ru" | "rus" => "rus".to_string(),
        "nl" | "nld" | "dut" => "nld".to_string(),
        other => other.to_string(),
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct DetectedHdr {
    hdr10: bool,
    hdr10_plus: bool,
    dolby_vision: bool,
    hlg: bool,
}

impl DetectedHdr {
    fn any_hdr(&self) -> bool {
        self.hdr10 || self.hdr10_plus || self.dolby_vision || self.hlg
    }
}

fn detect_hdr_tags(vs: &Value) -> DetectedHdr {
    let mut d = DetectedHdr::default();
    let transfer = vs
        .get("color_transfer")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if transfer == "smpte2084" {
        d.hdr10 = true;
    } else if transfer == "arib-std-b67" {
        d.hlg = true;
    }

    let tag_str = vs
        .get("codec_tag_string")
        .and_then(Value::as_str)
        .unwrap_or("")
        .to_ascii_lowercase();
    if matches!(tag_str.as_str(), "dvhe" | "dvh1" | "dvav" | "dva1" | "dav1") {
        d.dolby_vision = true;
    }

    if let Some(side_data) = vs.get("side_data_list").and_then(Value::as_array) {
        for sd in side_data {
            let ty = sd
                .get("side_data_type")
                .and_then(Value::as_str)
                .unwrap_or("")
                .to_ascii_lowercase();
            if ty.contains("dovi") || ty.contains("dolby vision") {
                d.dolby_vision = true;
            }
            if ty.contains("2094-40") || ty.contains("hdr10+") || ty.contains("hdr10plus") {
                d.hdr10_plus = true;
                d.hdr10 = true;
            }
            if ty.contains("mastering display") || ty.contains("content light level") {
                d.hdr10 = true;
            }
        }
    }

    if let Some(hdr_tag) = vs
        .get("tags")
        .and_then(|t| t.get("hdr_format").or_else(|| t.get("HDR")))
        .and_then(Value::as_str)
    {
        let h = hdr_tag.to_ascii_lowercase();
        if h.contains("dv") || h.contains("dovi") || h.contains("dolby") {
            d.dolby_vision = true;
        }
        if h.contains("hdr10+") || h.contains("hdr10plus") {
            d.hdr10_plus = true;
            d.hdr10 = true;
        } else if h.contains("hdr10") {
            d.hdr10 = true;
        }
        if h.contains("hlg") {
            d.hlg = true;
        }
    }
    d
}

fn hdr_satisfies(req: HdrRequirement, d: &DetectedHdr) -> bool {
    match req {
        HdrRequirement::Sdr => !d.any_hdr(),
        HdrRequirement::AnyHdr => d.any_hdr(),
        HdrRequirement::Hdr10 => d.hdr10,
        HdrRequirement::Hdr10Plus => d.hdr10_plus,
        HdrRequirement::DolbyVision => d.dolby_vision,
        HdrRequirement::Hlg => d.hlg,
    }
}

fn detect_reencode_marker(
    format_obj: Option<&serde_json::Map<String, Value>>,
    video_stream: Option<&Value>,
    file_names: &[String],
) -> Option<String> {
    let mut haystacks: Vec<String> = Vec::new();
    if let Some(tags) = format_obj
        .and_then(|f| f.get("tags"))
        .and_then(Value::as_object)
    {
        for key in ["encoder", "ENCODER", "writing_app", "WRITING_APP"] {
            if let Some(s) = tags.get(key).and_then(Value::as_str) {
                haystacks.push(s.to_ascii_lowercase());
            }
        }
    }
    if let Some(tags) = video_stream
        .and_then(|v| v.get("tags"))
        .and_then(Value::as_object)
    {
        for key in [
            "encoder",
            "ENCODER",
            "handler_name",
            "_STATISTICS_WRITING_APP",
        ] {
            if let Some(s) = tags.get(key).and_then(Value::as_str) {
                haystacks.push(s.to_ascii_lowercase());
            }
        }
    }
    for name in file_names {
        haystacks.push(name.to_ascii_lowercase());
    }
    for text in haystacks {
        for marker in REENCODE_MARKERS {
            if text.contains(marker) {
                return Some((*marker).to_string());
            }
        }
    }
    None
}

/// Local library probe summary evaluated for 1-click Bounty Hunter matching.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct LocalLibraryItem {
    pub media_file_id: String,
    pub title: String,
    pub media_kind: String,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<u64>,
    pub tvdb_id: Option<u64>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub total_bytes: u64,
    pub file_names: Vec<String>,
    pub probe_json: Value,
    /// When `true` (e.g., BTN/PTP/exclusive source), item is excluded from bounty suggestions.
    pub is_exclusive_or_blocked: bool,
}

/// 1-click Bounty Hunter match linking an open request to a verified local library item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BountyHunterCandidate {
    pub request_id: String,
    pub request_title: String,
    pub media_file_id: String,
    pub item_title: String,
    pub escrow_mbp: i64,
    pub estimated_burn_mbp: i64,
    pub estimated_net_payout_mbp: i64,
    pub expires_at: String,
}

/// Input parameters for creating a new escrowed `SwarmRequest`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CreateRequestInput {
    pub request_id: String,
    pub requester_id: String,
    pub requester_subtree: String,
    pub requester_subnet: SubnetPrefix,
    pub requester_is_vanguard: bool,
    pub media_kind: String,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<u64>,
    pub tvdb_id: Option<u64>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub title: String,
    pub peer_notes: Option<String>,
    pub quality_contract: QualityContract,
    pub amount_mbp: i64,
}

/// Atomic authority snapshot verified inside `submit_fill`'s `BEGIN IMMEDIATE` transaction
/// before mutating `swarm_requests` (eliminates TOCTOU against concurrent cryo/revocation/subnet updates).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FillAuthorityGuard {
    pub expected_member_id: String,
    pub expected_lease_id: String,
    pub expected_cert_json: String,
    pub expected_subnet_json: String,
}

/// Input parameters for submitting a request fulfillment after local `monarr-probe` inspection.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SubmitFillInput {
    pub request_id: String,
    pub fulfiller_id: String,
    pub fulfiller_subtree: String,
    pub fulfiller_subnet: SubnetPrefix,
    pub info_hash_v1: String,
    pub probe_json: Value,
    pub total_bytes: u64,
    pub file_names: Vec<String>,
    #[serde(default)]
    pub authority_guard: Option<FillAuthorityGuard>,
}

/// Input parameters for opening a dispute against a `pending_hold` fulfillment.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OpenDisputeInput {
    pub request_id: String,
    pub dispute_id: String,
    pub disputer_id: String,
    /// Trusted roster including topology for any third-party disputer.
    pub arbitrator_pool: Vec<ArbitratorCandidate>,
    pub peer_reason: Option<String>,
}

/// Read-only HFE 2-phase confirmation preview showing exact `mBP` escrow and burn impact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RequestCostPreview {
    pub pledge_mbp: i64,
    pub projected_burn_mbp: i64,
    pub projected_net_payout_mbp: i64,
    pub vanguard_exempt_applied: bool,
}

/// Read projection of a persisted `SwarmRequest`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SwarmRequestView {
    pub request_id: String,
    pub requester_id: String,
    pub media_kind: String,
    pub imdb_id: Option<String>,
    pub tmdb_id: Option<u64>,
    pub tvdb_id: Option<u64>,
    pub season: Option<u32>,
    pub episode: Option<u32>,
    pub title: String,
    pub fenced_peer_notes: Option<String>,
    pub quality_contract: QualityContract,
    pub escrow_mbp: i64,
    pub burn_mbp: i64,
    pub status: String,
    pub filled_info_hash: Option<String>,
    pub filler_id: Option<String>,
    pub filled_at: Option<String>,
    pub pos_hold_until: Option<String>,
    pub dispute_id: Option<String>,
    pub expires_at: String,
    pub econ: SwarmRequest,
}

/// Outcome of evaluating a `pending_hold` request's `72h >= 95%` PoS Hold gate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum PosHoldEvaluation {
    Settled {
        outcome: SettleOutcome,
        pos_passed: u32,
        pos_total: u32,
    },
    Reopened {
        pos_passed: u32,
        pos_total: u32,
    },
}

/// Outcome of recording a `2-of-3` dispute arbitration vote.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum DisputeVoteOutcome {
    Pending { votes_cast: usize },
    UpheldReopened,
    RejectedPendingHold,
    RejectedSettled { outcome: SettleOutcome },
}

/// Internal serialized envelope persisted in `swarm_requests.signed_manifest_json`.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct PersistedRequestMeta {
    econ: SwarmRequest,
    fenced_peer_notes: Option<String>,
    fulfiller_subtree: Option<String>,
    fulfiller_subnet: Option<SubnetPrefix>,
    counted_pos_challenge_ids: BTreeSet<String>,
    fenced_dispute_reason: Option<String>,
}

/// Compute exact projected burn across pledges: Vanguard `0%` applies strictly to Vanguard's share.
pub fn compute_projected_burn_mbp(pledges: &[RequestPledge]) -> Result<i64> {
    let mut burn: i64 = 0;
    for p in pledges {
        if !p.is_vanguard_at_pledge {
            let fee = p
                .amount_mbp
                .checked_mul(monarr_swarm_econ::ledger::REQUEST_BURN_BPS)
                .ok_or_else(|| MonarrError::Policy("request burn overflow".into()))?
                / 10_000;
            burn = burn
                .checked_add(fee)
                .ok_or_else(|| MonarrError::Policy("request burn sum overflow".into()))?;
        }
    }
    Ok(burn)
}

/// Compute total pledged `mBP` using checked `i64` arithmetic.
fn compute_total_pledged_mbp(pledges: &[RequestPledge]) -> Result<i64> {
    let mut total: i64 = 0;
    for p in pledges {
        total = total
            .checked_add(p.amount_mbp)
            .ok_or_else(|| MonarrError::Policy("request escrow overflow".into()))?;
    }
    Ok(total)
}

/// Headless runtime service persisting escrowed `SwarmRequest` lifecycles in `SwarmDb`.
#[derive(Clone)]
pub struct SwarmRequestService {
    swarm_db: SwarmDb,
}

pub(crate) fn validate_request_fields(title: &str, kind: &str) -> Result<()> {
    if title.trim().is_empty() || title.len() > 512 {
        return Err(MonarrError::Policy(
            "request title must be 1..=512 characters".into(),
        ));
    }
    if !matches!(
        kind.to_ascii_lowercase().as_str(),
        "movie" | "tv" | "music" | "book" | "other"
    ) {
        return Err(MonarrError::Policy(format!(
            "unsupported media_kind '{}'",
            kind
        )));
    }
    Ok(())
}

impl SwarmRequestService {
    pub fn new(swarm_db: SwarmDb) -> Self {
        Self { swarm_db }
    }

    pub fn db(&self) -> &SwarmDb {
        &self.swarm_db
    }

    /// 2-phase dry-run preview showing exact `mBP` burn/payout impact before locking funds.
    pub fn preview_create(amount_mbp: i64, is_vanguard: bool) -> Result<RequestCostPreview> {
        if amount_mbp < MIN_REQUEST_MBP {
            return Err(map_econ_err(EconError::InvalidAmount(
                "initial request must be >= 1,000 BP",
            )));
        }
        let burn = if is_vanguard {
            0
        } else {
            amount_mbp
                .checked_mul(monarr_swarm_econ::ledger::REQUEST_BURN_BPS)
                .ok_or_else(|| MonarrError::Policy("preview overflow".into()))?
                / 10_000
        };
        Ok(RequestCostPreview {
            pledge_mbp: amount_mbp,
            projected_burn_mbp: burn,
            projected_net_payout_mbp: amount_mbp - burn,
            vanguard_exempt_applied: is_vanguard,
        })
    }

    /// 2-phase dry-run preview for a co-fund pledge (`>= 250 BP`).
    pub fn preview_cofund(amount_mbp: i64, is_vanguard: bool) -> Result<RequestCostPreview> {
        if amount_mbp < MIN_COFUND_MBP {
            return Err(map_econ_err(EconError::InvalidAmount(
                "co-fund must be >= 250 BP",
            )));
        }
        let burn = if is_vanguard {
            0
        } else {
            amount_mbp
                .checked_mul(monarr_swarm_econ::ledger::REQUEST_BURN_BPS)
                .ok_or_else(|| MonarrError::Policy("preview overflow".into()))?
                / 10_000
        };
        Ok(RequestCostPreview {
            pledge_mbp: amount_mbp,
            projected_burn_mbp: burn,
            projected_net_payout_mbp: amount_mbp - burn,
            vanguard_exempt_applied: is_vanguard,
        })
    }

    /// Create an `open` escrowed request (`>= 1,000 BP`, atomic `REQ_LOCK`).
    pub async fn create_request(
        &self,
        input: CreateRequestInput,
        now_secs: i64,
    ) -> Result<SwarmRequestView> {
        validate_id(&input.request_id, "request_id")?;
        validate_id(&input.requester_id, "requester_id")?;
        validate_id(&input.requester_subtree, "requester_subtree")?;
        validate_request_fields(&input.title, &input.media_kind)?;
        let fenced_notes = input
            .peer_notes
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| fence_untrusted_text(s, MAX_UNTRUSTED_NOTE_CHARS));
        let contract_json = serde_json::to_string(&input.quality_contract)
            .map_err(|e| MonarrError::Parse(format!("serialize QualityContract: {e}")))?;
        let now_rfc = secs_to_rfc3339(now_secs)?;
        let expires_rfc = secs_to_rfc3339(
            now_secs
                .checked_add(REQUEST_EXPIRY_SECS)
                .ok_or_else(|| MonarrError::Policy("expiry timestamp overflow".into()))?,
        )?;
        let media_kind = input.media_kind.to_ascii_lowercase();
        let ref_id = input.request_id.clone();

        self.swarm_db
            .call_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(format!("req create begin: {e}")))?;
                let existing: Option<String> = tx
                    .query_row(
                        "SELECT request_id FROM swarm_requests WHERE request_id = ?1",
                        params![input.request_id],
                        |r| r.get(0),
                    )
                    .optional()
                    .map_err(|e| MonarrError::Database(format!("req exists check: {e}")))?;
                if existing.is_some() {
                    return Err(MonarrError::Policy(format!(
                        "request '{}' already exists",
                        input.request_id
                    )));
                }

                let mut ledger = Ledger::new();
                let user_bal = account_balance_in_tx(&tx, &format!("USER:{}", input.requester_id))?;
                hydrate_ledger_account(
                    &mut ledger,
                    AccountId::user(input.requester_id.as_str()),
                    user_bal,
                    now_secs,
                )?;
                let pre_len = ledger.journal().len();
                let econ = SwarmRequest::create(
                    &mut ledger,
                    input.request_id.clone(),
                    MemberId::new(input.requester_id.as_str()),
                    MemberId::new(input.requester_subtree.as_str()),
                    input.requester_subnet,
                    input.amount_mbp,
                    input.requester_is_vanguard,
                    now_secs,
                )
                .map_err(map_econ_err)?;

                persist_new_ledger_txs(
                    &tx,
                    &ledger.journal()[pre_len..],
                    epoch_day_from_secs(now_secs),
                    Some(&ref_id),
                    &now_rfc,
                )?;

                let escrow_mbp = compute_total_pledged_mbp(&econ.pledges)?;
                let burn_mbp = compute_projected_burn_mbp(&econ.pledges)?;
                let meta = PersistedRequestMeta {
                    econ: econ.clone(),
                    fenced_peer_notes: fenced_notes.clone(),
                    fulfiller_subtree: None,
                    fulfiller_subnet: None,
                    counted_pos_challenge_ids: BTreeSet::new(),
                    fenced_dispute_reason: None,
                };
                let meta_json = serde_json::to_string(&meta)
                    .map_err(|e| MonarrError::Parse(format!("serialize request meta: {e}")))?;

                tx.execute(
                    "INSERT INTO swarm_requests (
                        request_id, requester_id, media_kind, imdb_id, tmdb_id, tvdb_id,
                        season, episode, title, quality_contract_json,
                        escrow_mbp, burn_mbp, status, expires_at, signed_manifest_json, updated_at
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, 'open', ?13, ?14, ?15
                     )",
                    params![
                        input.request_id,
                        input.requester_id,
                        media_kind,
                        input.imdb_id,
                        input.tmdb_id.and_then(|v| i64::try_from(v).ok()),
                        input.tvdb_id.and_then(|v| i64::try_from(v).ok()),
                        input.season.map(i64::from),
                        input.episode.map(i64::from),
                        input.title,
                        contract_json,
                        escrow_mbp,
                        burn_mbp,
                        expires_rfc,
                        meta_json,
                        now_rfc,
                    ],
                )
                .map_err(|e| MonarrError::Database(format!("req insert failed: {e}")))?;

                tx.commit()
                    .map_err(|e| MonarrError::Database(format!("req create commit: {e}")))?;

                Ok(SwarmRequestView {
                    request_id: input.request_id,
                    requester_id: input.requester_id,
                    media_kind,
                    imdb_id: input.imdb_id,
                    tmdb_id: input.tmdb_id,
                    tvdb_id: input.tvdb_id,
                    season: input.season,
                    episode: input.episode,
                    title: input.title,
                    fenced_peer_notes: fenced_notes,
                    quality_contract: input.quality_contract,
                    escrow_mbp,
                    burn_mbp,
                    status: "open".to_string(),
                    filled_info_hash: None,
                    filler_id: None,
                    filled_at: None,
                    pos_hold_until: None,
                    dispute_id: None,
                    expires_at: expires_rfc,
                    econ,
                })
            })
            .await
    }

    /// Add a co-fund pledge (`>= 250 BP`). Vanguard `0%` applies strictly to that share.
    pub async fn cofund_request(
        &self,
        request_id: &str,
        contributor_id: &str,
        amount_mbp: i64,
        is_vanguard: bool,
        now_secs: i64,
    ) -> Result<SwarmRequestView> {
        validate_id(request_id, "request_id")?;
        validate_id(contributor_id, "contributor_id")?;
        let req_id = request_id.to_string();
        let contrib = contributor_id.to_string();
        let now_rfc = secs_to_rfc3339(now_secs)?;

        self.swarm_db
            .call_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(format!("req cofund begin: {e}")))?;
                let mut row = load_request_row(&tx, &req_id)?;
                let mut ledger = Ledger::new();
                let bal = account_balance_in_tx(&tx, &format!("USER:{contrib}"))?;
                hydrate_ledger_account(
                    &mut ledger,
                    AccountId::user(contrib.as_str()),
                    bal,
                    now_secs,
                )?;
                let esc_bal = account_balance_in_tx(&tx, &format!("ESCROW:REQ:{req_id}"))?;
                hydrate_ledger_account(
                    &mut ledger,
                    AccountId::EscrowReq(req_id.clone()),
                    esc_bal,
                    now_secs,
                )?;
                let pre_len = ledger.journal().len();
                row.meta
                    .econ
                    .co_fund(
                        &mut ledger,
                        MemberId::new(contrib.as_str()),
                        amount_mbp,
                        is_vanguard,
                        now_secs,
                    )
                    .map_err(map_econ_err)?;

                persist_new_ledger_txs(
                    &tx,
                    &ledger.journal()[pre_len..],
                    epoch_day_from_secs(now_secs),
                    Some(&req_id),
                    &now_rfc,
                )?;
                row.escrow_mbp = compute_total_pledged_mbp(&row.meta.econ.pledges)?;
                row.burn_mbp = compute_projected_burn_mbp(&row.meta.econ.pledges)?;
                save_request_row(&tx, &row, &now_rfc)?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(format!("req cofund commit: {e}")))?;
                Ok(row.into_view())
            })
            .await
    }

    /// Run mechanical `monarr-probe` [`QualityContract`] verification strictly BEFORE
    /// transitioning `open`/`reopened` -> `pending_hold` (`72h` PoS Hold).
    pub async fn submit_fill(
        &self,
        input: SubmitFillInput,
        now_secs: i64,
    ) -> Result<SwarmRequestView> {
        validate_id(&input.request_id, "request_id")?;
        validate_id(&input.fulfiller_id, "fulfiller_id")?;
        validate_id(&input.fulfiller_subtree, "fulfiller_subtree")?;
        validate_hex40(&input.info_hash_v1, "info_hash_v1")?;

        let now_rfc = secs_to_rfc3339(now_secs)?;
        let hold_until_rfc = secs_to_rfc3339(
            now_secs
                .checked_add(REQUEST_HOLD_SECS)
                .ok_or_else(|| MonarrError::Policy("hold timestamp overflow".into()))?,
        )?;
        let req_id = input.request_id.clone();

        if let Some(guard) = input.authority_guard.as_ref() {
            if guard.expected_member_id != input.fulfiller_id {
                return Err(MonarrError::Policy(
                    "fill authority member_id mismatch".into(),
                ));
            }
        }

        self.swarm_db
            .call_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(format!("req fill begin: {e}")))?;
                if let Some(guard) = input.authority_guard.as_ref() {
                    let authorized: bool = tx
                        .query_row(
                            "SELECT EXISTS(
                                SELECT 1
                                FROM swarm_controls c
                                JOIN swarm_identity i ON i.singleton = c.singleton
                                JOIN swarm_standing_leases l ON l.member_id = i.member_id
                                WHERE c.singleton = 1
                                  AND c.cryo = 0
                                  AND c.member_cert_json = ?2
                                  AND c.subnet_json = ?3
                                  AND i.member_id = ?1
                                  AND l.lease_id = ?4
                                  AND l.member_id = ?1
                                  AND l.revoked_at IS NULL
                                  AND l.standing = 'ACTIVE'
                                  AND unixepoch(l.expires_at) > ?5
                                  AND unixepoch(l.issued_at) <= ?5
                                  AND NOT EXISTS(
                                      SELECT 1 FROM swarm_revocation_deltas d
                                      WHERE d.target_id IN (i.member_id, i.cluster_supernode_id, l.lease_id)
                                  )
                            )",
                            params![
                                guard.expected_member_id,
                                guard.expected_cert_json,
                                guard.expected_subnet_json,
                                guard.expected_lease_id,
                                now_secs,
                            ],
                            |r| r.get(0),
                        )
                        .map_err(|e| {
                            MonarrError::Database(format!("req fill authority check: {e}"))
                        })?;
                    if !authorized {
                        return Err(MonarrError::Policy(
                            "fill authority changed or revoked before commit".into(),
                        ));
                    }
                }
                let mut row = load_request_row(&tx, &req_id)?;
                let check = row.quality_contract.verify_probe(
                    &input.probe_json,
                    input.total_bytes,
                    &input.file_names,
                );
                if !check.passed {
                    return Err(MonarrError::Policy(format!(
                        "QualityContract rejected fill: {}",
                        check.reasons.join("; ")
                    )));
                }
                row.meta
                    .econ
                    .submit_fulfillment(MemberId::new(input.fulfiller_id.as_str()), true, now_secs)
                    .map_err(map_econ_err)?;
                row.status = "pending_hold".to_string();
                row.filled_info_hash = Some(input.info_hash_v1);
                row.filler_id = Some(input.fulfiller_id);
                row.filled_at = Some(now_rfc.clone());
                row.pos_hold_until = Some(hold_until_rfc);
                row.meta.fulfiller_subtree = Some(input.fulfiller_subtree);
                row.meta.fulfiller_subnet = Some(input.fulfiller_subnet);
                row.meta.counted_pos_challenge_ids.clear();
                save_request_row(&tx, &row, &now_rfc)?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(format!("req fill commit: {e}")))?;
                Ok(row.into_view())
            })
            .await
    }

    /// Record a PoS verification sample against a `pending_hold` request.
    pub async fn record_pos_sample(
        &self,
        request_id: &str,
        passed: bool,
        now_secs: i64,
    ) -> Result<SwarmRequestView> {
        validate_id(request_id, "request_id")?;
        let req_id = request_id.to_string();
        let now_rfc = secs_to_rfc3339(now_secs)?;
        self.swarm_db
            .call_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(format!("pos sample begin: {e}")))?;
                let mut row = load_request_row(&tx, &req_id)?;
                if !matches!(&row.meta.econ.state, RequestState::PendingHold { hold_started_at, .. }
                    if (0..=REQUEST_HOLD_SECS).contains(&now_secs.saturating_sub(*hold_started_at)))
                {
                    return Err(MonarrError::Policy(
                        "PoS sample outside request hold".into(),
                    ));
                }
                row.meta
                    .econ
                    .record_pos_sample(passed)
                    .map_err(map_econ_err)?;
                save_request_row(&tx, &row, &now_rfc)?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(format!("pos sample commit: {e}")))?;
                Ok(row.into_view())
            })
            .await
    }

    /// Evaluate the `72h >= 95%` PoS Hold gate.
    ///
    /// Absorbs any uncounted `swarm_pos_journal` rows matching `(filled_info_hash, filler_id)`
    /// recorded since `filled_at`, then settles atomically (`REQ_SETTLE`, `SUM == 0`) or
    /// reopens the request if pass rate `< 95%`.
    pub async fn evaluate_pos_hold(
        &self,
        request_id: &str,
        now_secs: i64,
    ) -> Result<PosHoldEvaluation> {
        validate_id(request_id, "request_id")?;
        let req_id = request_id.to_string();
        let now_rfc = secs_to_rfc3339(now_secs)?;
        self.swarm_db
            .call_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(format!("pos eval begin: {e}")))?;
                let mut row = load_request_row(&tx, &req_id)?;

                if let (Some(ih), Some(filler), Some(filled_at)) = (
                    row.filled_info_hash.as_deref(),
                    row.filler_id.as_deref(),
                    row.filled_at.as_deref(),
                ) {
                    let hold_until = row.pos_hold_until.as_deref().ok_or_else(|| {
                        MonarrError::Policy("missing request hold deadline".into())
                    })?;
                    let journal_samples =
                        load_pos_journal_samples(&tx, ih, filler, filled_at, hold_until)?;
                    for (challenge_id, outcome) in journal_samples {
                        if row.meta.counted_pos_challenge_ids.insert(challenge_id) {
                            let ok = matches!(
                                outcome.to_ascii_lowercase().as_str(),
                                "pass" | "passed" | "ok"
                            );
                            row.meta.econ.record_pos_sample(ok).map_err(map_econ_err)?;
                        }
                    }
                }

                let (pos_passed, pos_total) = match &row.meta.econ.state {
                    RequestState::PendingHold {
                        pos_passed,
                        pos_total,
                        ..
                    } => (*pos_passed, *pos_total),
                    _ => {
                        return Err(map_econ_err(EconError::InvalidRequestTransition(
                            "not in PENDING_HOLD",
                        )))
                    }
                };

                if pos_total == 0 {
                    return Err(MonarrError::Policy("no PoS evidence for this hold".into()));
                }
                let mut ledger = Ledger::new();
                let esc_bal = account_balance_in_tx(&tx, &format!("ESCROW:REQ:{req_id}"))?;
                hydrate_ledger_account(
                    &mut ledger,
                    AccountId::EscrowReq(req_id.clone()),
                    esc_bal,
                    now_secs,
                )?;
                let pre_len = ledger.journal().len();
                let eval_res = row.meta.econ.try_settle(&mut ledger, now_secs);
                match eval_res {
                    Ok(outcome) => {
                        persist_new_ledger_txs(
                            &tx,
                            &ledger.journal()[pre_len..],
                            epoch_day_from_secs(now_secs),
                            Some(&req_id),
                            &now_rfc,
                        )?;
                        row.status = "settled".to_string();
                        row.burn_mbp = outcome.burn_mbp;
                        save_request_row(&tx, &row, &now_rfc)?;
                        tx.commit().map_err(|e| {
                            MonarrError::Database(format!("pos settle commit: {e}"))
                        })?;
                        Ok(PosHoldEvaluation::Settled {
                            outcome,
                            pos_passed,
                            pos_total,
                        })
                    }
                    Err(err) if matches!(row.meta.econ.state, RequestState::Reopened) => {
                        // Persist Reopened transition when PoS pass rate < 95%.
                        let _ = err;
                        row.status = "reopened".to_string();
                        row.filled_info_hash = None;
                        row.filler_id = None;
                        row.filled_at = None;
                        row.pos_hold_until = None;
                        row.meta.fulfiller_subtree = None;
                        row.meta.fulfiller_subnet = None;
                        row.meta.counted_pos_challenge_ids.clear();
                        row.dispute_id = None;
                        save_request_row(&tx, &row, &now_rfc)?;
                        tx.commit().map_err(|e| {
                            MonarrError::Database(format!("pos reopen commit: {e}"))
                        })?;
                        Ok(PosHoldEvaluation::Reopened {
                            pos_passed,
                            pos_total,
                        })
                    }
                    Err(err) => Err(map_econ_err(err)),
                }
            })
            .await
    }

    /// Open a dispute during `pending_hold`: locks `250 BP` bond (`DISPUTE_LOCK`) and
    /// selects `3` cross-subtree, cross-`/24`/`/48` `Sentinel+`/Supernode arbitrators.
    pub async fn open_dispute(
        &self,
        input: OpenDisputeInput,
        now_secs: i64,
    ) -> Result<Vec<MemberId>> {
        validate_id(&input.request_id, "request_id")?;
        validate_id(&input.dispute_id, "dispute_id")?;
        validate_id(&input.disputer_id, "disputer_id")?;
        let now_rfc = secs_to_rfc3339(now_secs)?;
        let fenced_reason = input
            .peer_reason
            .as_deref()
            .filter(|s| !s.trim().is_empty())
            .map(|s| fence_untrusted_text(s, MAX_UNTRUSTED_NOTE_CHARS));

        self.swarm_db
            .call_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(format!("dispute open begin: {e}")))?;
                let mut row = load_request_row(&tx, &input.request_id)?;
                if row.dispute_id.is_some() {
                    return Err(MonarrError::Policy("fill already disputed".into()));
                }
                let fill_subtree = row
                    .meta
                    .fulfiller_subtree
                    .clone()
                    .ok_or_else(|| MonarrError::Policy("missing fulfiller_subtree".into()))?;
                let fill_subnet = row
                    .meta
                    .fulfiller_subnet
                    .clone()
                    .ok_or_else(|| MonarrError::Policy("missing fulfiller_subnet".into()))?;

                let mut ledger = Ledger::new();
                let bal = account_balance_in_tx(&tx, &format!("USER:{}", input.disputer_id))?;
                hydrate_ledger_account(
                    &mut ledger,
                    AccountId::user(input.disputer_id.as_str()),
                    bal,
                    now_secs,
                )?;
                let pre_len = ledger.journal().len();
                let chosen = row
                    .meta
                    .econ
                    .open_dispute(
                        &mut ledger,
                        input.dispute_id.clone(),
                        MemberId::new(input.disputer_id.as_str()),
                        &MemberId::new(fill_subtree.as_str()),
                        &fill_subnet,
                        &input.arbitrator_pool,
                        now_secs,
                    )
                    .map_err(map_econ_err)?;

                persist_new_ledger_txs(
                    &tx,
                    &ledger.journal()[pre_len..],
                    epoch_day_from_secs(now_secs),
                    Some(&input.request_id),
                    &now_rfc,
                )?;
                row.status = "disputed".to_string();
                row.dispute_id = Some(input.dispute_id);
                row.meta.fenced_dispute_reason = fenced_reason;
                save_request_row(&tx, &row, &now_rfc)?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(format!("dispute open commit: {e}")))?;
                Ok(chosen)
            })
            .await
    }

    /// Record a `2-of-3` arbitration vote and settle atomically when majority is reached.
    /// Majority arbitrators receive `50 BP` stipend capped at `500 BP/wk` persisted in `swarm.db`.
    pub async fn vote_dispute(
        &self,
        request_id: &str,
        arbitrator_id: &str,
        uphold_dispute: bool,
        now_secs: i64,
    ) -> Result<DisputeVoteOutcome> {
        validate_id(request_id, "request_id")?;
        validate_id(arbitrator_id, "arbitrator_id")?;
        let req_id = request_id.to_string();
        let arb_id = arbitrator_id.to_string();
        let now_rfc = secs_to_rfc3339(now_secs)?;
        let week_cutoff = secs_to_rfc3339(now_secs.saturating_sub(7 * SECS_PER_DAY))?;

        self.swarm_db
            .call_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(format!("dispute vote begin: {e}")))?;
                let mut row = load_request_row(&tx, &req_id)?;
                let (dispute_id, arbitrators) = match &row.meta.econ.state {
                    RequestState::Disputed(rec) => {
                        (rec.dispute_id.clone(), rec.arbitrators.clone())
                    }
                    _ => {
                        return Err(map_econ_err(EconError::InvalidRequestTransition(
                            "request not disputed",
                        )))
                    }
                };

                let mut weekly_stipends: BTreeMap<MemberId, i64> = BTreeMap::new();
                for arb in &arbitrators {
                    let used = query_weekly_arb_stipend_mbp(&tx, arb.as_str(), &week_cutoff)?;
                    if used > 0 {
                        weekly_stipends.insert(arb.clone(), used);
                    }
                }

                let mut ledger = Ledger::new();
                let req_esc_bal = account_balance_in_tx(&tx, &format!("ESCROW:REQ:{req_id}"))?;
                hydrate_ledger_account(
                    &mut ledger,
                    AccountId::EscrowReq(req_id.clone()),
                    req_esc_bal,
                    now_secs,
                )?;
                let disp_esc_bal =
                    account_balance_in_tx(&tx, &format!("ESCROW:DISPUTE:{dispute_id}"))?;
                hydrate_ledger_account(
                    &mut ledger,
                    AccountId::EscrowDispute(dispute_id.clone()),
                    disp_esc_bal,
                    now_secs,
                )?;
                let pre_len = ledger.journal().len();
                let res = row
                    .meta
                    .econ
                    .vote_dispute(
                        &mut ledger,
                        &MemberId::new(arb_id.as_str()),
                        uphold_dispute,
                        &mut weekly_stipends,
                        now_secs,
                    )
                    .map_err(map_econ_err)?;

                persist_new_ledger_txs(
                    &tx,
                    &ledger.journal()[pre_len..],
                    epoch_day_from_secs(now_secs),
                    Some(&req_id),
                    &now_rfc,
                )?;

                let outcome = match res {
                    Some(settled) => {
                        row.status = "settled".to_string();
                        row.burn_mbp = settled.burn_mbp;
                        DisputeVoteOutcome::RejectedSettled { outcome: settled }
                    }
                    None => match &row.meta.econ.state {
                        RequestState::Reopened => {
                            row.status = "reopened".to_string();
                            row.filled_info_hash = None;
                            row.filler_id = None;
                            row.filled_at = None;
                            row.pos_hold_until = None;
                            row.dispute_id = None;
                            row.meta.fulfiller_subtree = None;
                            row.meta.fulfiller_subnet = None;
                            row.meta.counted_pos_challenge_ids.clear();
                            DisputeVoteOutcome::UpheldReopened
                        }
                        RequestState::PendingHold { .. } => {
                            row.status = "pending_hold".to_string();
                            DisputeVoteOutcome::RejectedPendingHold
                        }
                        RequestState::Disputed(rec) => DisputeVoteOutcome::Pending {
                            votes_cast: rec.votes.len(),
                        },
                        _ => DisputeVoteOutcome::Pending { votes_cast: 0 },
                    },
                };
                save_request_row(&tx, &row, &now_rfc)?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(format!("dispute vote commit: {e}")))?;
                Ok(outcome)
            })
            .await
    }

    /// Expire all `open`/`reopened` requests past `90d` (`REQ_EXPIRE_90D`, `0%` burn refund).
    pub async fn expire_due_requests(&self, now_secs: i64) -> Result<Vec<String>> {
        self.expire_due_batch(now_secs, -1).await
    }

    pub(super) async fn expire_due_batch(&self, now_secs: i64, limit: i64) -> Result<Vec<String>> {
        let now_rfc = secs_to_rfc3339(now_secs)?;
        self.swarm_db
            .call_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(format!("req expire begin: {e}")))?;
                let due_ids: Vec<String> = {
                    let mut stmt = tx
                        .prepare(
                            "SELECT request_id FROM swarm_requests \
                             WHERE status IN ('open', 'reopened') AND expires_at <= ?1 \
                             ORDER BY expires_at ASC, request_id ASC LIMIT ?2",
                        )
                        .map_err(|e| MonarrError::Database(format!("req expire query: {e}")))?;
                    let rows = stmt
                        .query_map(params![now_rfc, limit], |r| r.get::<_, String>(0))
                        .map_err(|e| MonarrError::Database(format!("req expire rows: {e}")))?;
                    let mut out = Vec::new();
                    for r in rows {
                        out.push(
                            r.map_err(|e| MonarrError::Database(format!("req expire row: {e}")))?,
                        );
                    }
                    out
                };

                let mut expired = Vec::new();
                for req_id in due_ids {
                    let mut row = load_request_row(&tx, &req_id)?;
                    let mut ledger = Ledger::new();
                    let esc_bal = account_balance_in_tx(&tx, &format!("ESCROW:REQ:{req_id}"))?;
                    hydrate_ledger_account(
                        &mut ledger,
                        AccountId::EscrowReq(req_id.clone()),
                        esc_bal,
                        now_secs,
                    )?;
                    let pre_len = ledger.journal().len();
                    if row
                        .meta
                        .econ
                        .expire_if_due(&mut ledger, now_secs)
                        .map_err(map_econ_err)?
                    {
                        persist_new_ledger_txs(
                            &tx,
                            &ledger.journal()[pre_len..],
                            epoch_day_from_secs(now_secs),
                            Some(&req_id),
                            &now_rfc,
                        )?;
                        row.status = "expired_90d".to_string();
                        row.burn_mbp = 0;
                        save_request_row(&tx, &row, &now_rfc)?;
                        expired.push(req_id);
                    }
                }
                tx.commit()
                    .map_err(|e| MonarrError::Database(format!("req expire commit: {e}")))?;
                Ok(expired)
            })
            .await
    }

    /// Cancel an `open`/`reopened` request (`95%` refunded, `5%` burned).
    /// Fails closed unless `caller_id == requester_id`.
    pub async fn cancel_request(
        &self,
        request_id: &str,
        caller_id: &str,
        now_secs: i64,
    ) -> Result<SwarmRequestView> {
        validate_id(request_id, "request_id")?;
        validate_id(caller_id, "caller_id")?;
        let req_id = request_id.to_string();
        let caller = caller_id.to_string();
        let now_rfc = secs_to_rfc3339(now_secs)?;

        self.swarm_db
            .call_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Immediate)
                    .map_err(|e| MonarrError::Database(format!("req cancel begin: {e}")))?;
                let mut row = load_request_row(&tx, &req_id)?;
                if row.requester_id != caller {
                    return Err(MonarrError::Policy(
                        "only the original requester may cancel this request".into(),
                    ));
                }
                let mut ledger = Ledger::new();
                let esc_bal = account_balance_in_tx(&tx, &format!("ESCROW:REQ:{req_id}"))?;
                hydrate_ledger_account(
                    &mut ledger,
                    AccountId::EscrowReq(req_id.clone()),
                    esc_bal,
                    now_secs,
                )?;
                let pre_len = ledger.journal().len();
                row.meta
                    .econ
                    .cancel(&mut ledger, now_secs)
                    .map_err(map_econ_err)?;

                let new_txs = &ledger.journal()[pre_len..];
                let burn_mbp: i64 = new_txs
                    .iter()
                    .flat_map(|t| t.legs.iter())
                    .filter(|l| l.account == AccountId::BurnSink && l.delta_mbp > 0)
                    .map(|l| l.delta_mbp)
                    .sum();
                persist_new_ledger_txs(
                    &tx,
                    new_txs,
                    epoch_day_from_secs(now_secs),
                    Some(&req_id),
                    &now_rfc,
                )?;
                row.status = "cancelled".to_string();
                row.burn_mbp = burn_mbp;
                save_request_row(&tx, &row, &now_rfc)?;
                tx.commit()
                    .map_err(|e| MonarrError::Database(format!("req cancel commit: {e}")))?;
                Ok(row.into_view())
            })
            .await
    }

    /// Match open/reopened `swarm_requests` against local library probe summaries
    /// returning 1-click Bounty Hunter candidates (never suggesting blocked/exclusive items).
    pub async fn match_local_library(
        &self,
        items: &[LocalLibraryItem],
    ) -> Result<Vec<BountyHunterCandidate>> {
        let open_rows = self.list_open_requests().await?;
        let mut candidates = Vec::new();
        for req in &open_rows {
            for item in items {
                if item.is_exclusive_or_blocked {
                    continue;
                }
                if !req.media_kind.eq_ignore_ascii_case(&item.media_kind) {
                    continue;
                }
                if !external_id_matches(req, item) {
                    continue;
                }
                if req.season.is_some() && req.season != item.season {
                    continue;
                }
                if req.episode.is_some() && req.episode != item.episode {
                    continue;
                }
                let check = req.quality_contract.verify_probe(
                    &item.probe_json,
                    item.total_bytes,
                    &item.file_names,
                );
                if !check.passed {
                    continue;
                }
                candidates.push(BountyHunterCandidate {
                    request_id: req.request_id.clone(),
                    request_title: req.title.clone(),
                    media_file_id: item.media_file_id.clone(),
                    item_title: item.title.clone(),
                    escrow_mbp: req.escrow_mbp,
                    estimated_burn_mbp: req.burn_mbp,
                    estimated_net_payout_mbp: req.escrow_mbp.saturating_sub(req.burn_mbp),
                    expires_at: req.expires_at.clone(),
                });
            }
        }
        candidates.sort_by(|a, b| {
            b.estimated_net_payout_mbp
                .cmp(&a.estimated_net_payout_mbp)
                .then_with(|| a.request_id.cmp(&b.request_id))
        });
        Ok(candidates)
    }

    pub async fn get_request(&self, request_id: &str) -> Result<Option<SwarmRequestView>> {
        let req_id = request_id.to_string();
        self.swarm_db
            .call_conn(move |conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Deferred)
                    .map_err(|e| MonarrError::Database(format!("req get begin: {e}")))?;
                let opt = load_request_row_opt(&tx, &req_id)?;
                Ok(opt.map(RequestRow::into_view))
            })
            .await
    }

    pub async fn list_open_requests(&self) -> Result<Vec<SwarmRequestView>> {
        self.swarm_db
            .call_conn(|conn| {
                let tx = conn
                    .transaction_with_behavior(TransactionBehavior::Deferred)
                    .map_err(|e| MonarrError::Database(format!("req list begin: {e}")))?;
                let ids: Vec<String> = {
                    let mut stmt = tx
                        .prepare(
                            "SELECT request_id FROM swarm_requests \
                             WHERE status IN ('open', 'reopened') \
                             ORDER BY escrow_mbp DESC, request_id ASC",
                        )
                        .map_err(|e| MonarrError::Database(format!("req list prep: {e}")))?;
                    let rows = stmt
                        .query_map([], |r| r.get::<_, String>(0))
                        .map_err(|e| MonarrError::Database(format!("req list query: {e}")))?;
                    let mut out = Vec::new();
                    for r in rows {
                        out.push(
                            r.map_err(|e| MonarrError::Database(format!("req list row: {e}")))?,
                        );
                    }
                    out
                };
                let mut views = Vec::with_capacity(ids.len());
                for id in ids {
                    views.push(load_request_row(&tx, &id)?.into_view());
                }
                Ok(views)
            })
            .await
    }

    /// Expose the global ledger residual (`SUM(delta_mbp)` across all rows; MUST equal `0`).
    pub async fn ledger_residual_mbp(&self) -> Result<i64> {
        self.swarm_db
            .call_conn(|conn| {
                let sum: i64 = conn
                    .query_row(
                        "SELECT COALESCE(SUM(delta_mbp), 0) FROM swarm_ledger_legs",
                        [],
                        |r| r.get(0),
                    )
                    .map_err(|e| MonarrError::Database(format!("ledger residual query: {e}")))?;
                Ok(sum)
            })
            .await
    }

    /// Expose the weekly stipend cap constant (`500 BP`) and per-vote stipend (`50 BP`).
    pub const fn arbitrator_stipend_limits() -> (i64, i64) {
        (ARBITRATOR_STIPEND_MBP, ARBITRATOR_WEEKLY_CAP_MBP)
    }
}

fn external_id_matches(req: &SwarmRequestView, item: &LocalLibraryItem) -> bool {
    let imdb_hit = req
        .imdb_id
        .as_deref()
        .zip(item.imdb_id.as_deref())
        .is_some_and(|(a, b)| a.eq_ignore_ascii_case(b));
    let tmdb_hit = req.tmdb_id.zip(item.tmdb_id).is_some_and(|(a, b)| a == b);
    let tvdb_hit = req.tvdb_id.zip(item.tvdb_id).is_some_and(|(a, b)| a == b);
    imdb_hit || tmdb_hit || tvdb_hit
}

struct RequestRow {
    request_id: String,
    requester_id: String,
    media_kind: String,
    imdb_id: Option<String>,
    tmdb_id: Option<u64>,
    tvdb_id: Option<u64>,
    season: Option<u32>,
    episode: Option<u32>,
    title: String,
    quality_contract: QualityContract,
    escrow_mbp: i64,
    burn_mbp: i64,
    status: String,
    filled_info_hash: Option<String>,
    filler_id: Option<String>,
    filled_at: Option<String>,
    pos_hold_until: Option<String>,
    dispute_id: Option<String>,
    expires_at: String,
    meta: PersistedRequestMeta,
}

impl RequestRow {
    fn into_view(self) -> SwarmRequestView {
        SwarmRequestView {
            request_id: self.request_id,
            requester_id: self.requester_id,
            media_kind: self.media_kind,
            imdb_id: self.imdb_id,
            tmdb_id: self.tmdb_id,
            tvdb_id: self.tvdb_id,
            season: self.season,
            episode: self.episode,
            title: self.title,
            fenced_peer_notes: self.meta.fenced_peer_notes,
            quality_contract: self.quality_contract,
            escrow_mbp: self.escrow_mbp,
            burn_mbp: self.burn_mbp,
            status: self.status,
            filled_info_hash: self.filled_info_hash,
            filler_id: self.filler_id,
            filled_at: self.filled_at,
            pos_hold_until: self.pos_hold_until,
            dispute_id: self.dispute_id,
            expires_at: self.expires_at,
            econ: self.meta.econ,
        }
    }
}

fn load_request_row(tx: &Transaction<'_>, request_id: &str) -> Result<RequestRow> {
    load_request_row_opt(tx, request_id)?
        .ok_or_else(|| MonarrError::Policy(format!("request '{request_id}' not found")))
}

fn load_request_row_opt(tx: &Transaction<'_>, request_id: &str) -> Result<Option<RequestRow>> {
    let row = tx
        .query_row(
            "SELECT request_id, requester_id, media_kind, imdb_id, tmdb_id, tvdb_id,
                    season, episode, title, quality_contract_json,
                    escrow_mbp, burn_mbp, status, filled_info_hash, filler_id,
                    filled_at, pos_hold_until, dispute_id, expires_at, signed_manifest_json
             FROM swarm_requests WHERE request_id = ?1",
            params![request_id],
            |r| {
                Ok((
                    r.get::<_, String>(0)?,
                    r.get::<_, String>(1)?,
                    r.get::<_, String>(2)?,
                    r.get::<_, Option<String>>(3)?,
                    r.get::<_, Option<i64>>(4)?,
                    r.get::<_, Option<i64>>(5)?,
                    r.get::<_, Option<i64>>(6)?,
                    r.get::<_, Option<i64>>(7)?,
                    r.get::<_, String>(8)?,
                    r.get::<_, String>(9)?,
                    r.get::<_, i64>(10)?,
                    r.get::<_, i64>(11)?,
                    r.get::<_, String>(12)?,
                    r.get::<_, Option<String>>(13)?,
                    r.get::<_, Option<String>>(14)?,
                    r.get::<_, Option<String>>(15)?,
                    r.get::<_, Option<String>>(16)?,
                    r.get::<_, Option<String>>(17)?,
                    r.get::<_, String>(18)?,
                    r.get::<_, String>(19)?,
                ))
            },
        )
        .optional()
        .map_err(|e| MonarrError::Database(format!("load request failed: {e}")))?;
    let Some(t) = row else {
        return Ok(None);
    };
    let quality_contract: QualityContract = serde_json::from_str(&t.9)
        .map_err(|e| MonarrError::Parse(format!("decode QualityContract: {e}")))?;
    let meta: PersistedRequestMeta = serde_json::from_str(&t.19)
        .map_err(|e| MonarrError::Parse(format!("decode request meta: {e}")))?;
    Ok(Some(RequestRow {
        request_id: t.0,
        requester_id: t.1,
        media_kind: t.2,
        imdb_id: t.3,
        tmdb_id: t.4.map(|v| v.max(0) as u64),
        tvdb_id: t.5.map(|v| v.max(0) as u64),
        season: t.6.map(|v| v.max(0) as u32),
        episode: t.7.map(|v| v.max(0) as u32),
        title: t.8,
        quality_contract,
        escrow_mbp: t.10,
        burn_mbp: t.11,
        status: t.12,
        filled_info_hash: t.13,
        filler_id: t.14,
        filled_at: t.15,
        pos_hold_until: t.16,
        dispute_id: t.17,
        expires_at: t.18,
        meta,
    }))
}

fn save_request_row(tx: &Transaction<'_>, row: &RequestRow, now_rfc: &str) -> Result<()> {
    let meta_json = serde_json::to_string(&row.meta)
        .map_err(|e| MonarrError::Parse(format!("serialize request meta: {e}")))?;
    tx.execute(
        "UPDATE swarm_requests SET
            escrow_mbp = ?2,
            burn_mbp = ?3,
            status = ?4,
            filled_info_hash = ?5,
            filler_id = ?6,
            filled_at = ?7,
            pos_hold_until = ?8,
            dispute_id = ?9,
            signed_manifest_json = ?10,
            updated_at = ?11
         WHERE request_id = ?1",
        params![
            row.request_id,
            row.escrow_mbp,
            row.burn_mbp,
            row.status,
            row.filled_info_hash,
            row.filler_id,
            row.filled_at,
            row.pos_hold_until,
            row.dispute_id,
            meta_json,
            now_rfc,
        ],
    )
    .map_err(|e| MonarrError::Database(format!("update request failed: {e}")))?;
    Ok(())
}

fn load_pos_journal_samples(
    tx: &Transaction<'_>,
    info_hash_v1: &str,
    seeder_id: &str,
    filled_at_rfc: &str,
    hold_until_rfc: &str,
) -> Result<Vec<(String, String)>> {
    let mut stmt = tx
        .prepare(
            "SELECT challenge_id, outcome FROM swarm_pos_journal \
             WHERE info_hash_v1 = ?1 AND seeder_id = ?2 AND created_at BETWEEN ?3 AND ?4 \
             ORDER BY created_at ASC, challenge_id ASC",
        )
        .map_err(|e| MonarrError::Database(format!("pos journal prepare: {e}")))?;
    let rows = stmt
        .query_map(
            params![info_hash_v1, seeder_id, filled_at_rfc, hold_until_rfc],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?)),
        )
        .map_err(|e| MonarrError::Database(format!("pos journal query: {e}")))?;
    let mut out = Vec::new();
    for r in rows {
        out.push(r.map_err(|e| MonarrError::Database(format!("pos journal row: {e}")))?);
    }
    Ok(out)
}

fn query_weekly_arb_stipend_mbp(
    tx: &Transaction<'_>,
    member_id: &str,
    cutoff_rfc: &str,
) -> Result<i64> {
    let acct = format!("USER:{member_id}");
    let sum: i64 = tx
        .query_row(
            "SELECT COALESCE(SUM(l.delta_mbp), 0)
             FROM swarm_ledger_legs l
             JOIN swarm_ledger_tx t ON t.tx_id = l.tx_id
             WHERE l.account_id = ?1
               AND t.kind = 'RewardMint'
               AND t.idem_key LIKE 'rew:arb:%'
               AND l.delta_mbp > 0
               AND t.created_at >= ?2",
            params![acct, cutoff_rfc],
            |r| r.get(0),
        )
        .map_err(|e| MonarrError::Database(format!("weekly arb stipend query: {e}")))?;
    Ok(sum)
}

pub(crate) fn account_balance_in_tx(tx: &Transaction<'_>, account_id: &str) -> Result<i64> {
    let bal: i64 = tx
        .query_row(
            "SELECT COALESCE(SUM(delta_mbp), 0) FROM swarm_ledger_legs WHERE account_id = ?1",
            params![account_id],
            |r| r.get(0),
        )
        .map_err(|e| MonarrError::Database(format!("ledger balance in tx failed: {e}")))?;
    Ok(bal)
}

pub(crate) fn hydrate_ledger_account(
    ledger: &mut Ledger,
    account: AccountId,
    balance_mbp: i64,
    now_secs: i64,
) -> Result<()> {
    if balance_mbp <= 0 {
        return Ok(());
    }
    let idem_key = format!(
        "__hydrate__:{account}:{now_secs}:{}",
        ledger.journal().len()
    );
    ledger
        .commit(LedgerTx {
            idem_key,
            kind: TxKind::RewardMint,
            ts_secs: now_secs,
            legs: vec![
                monarr_swarm_econ::ledger::LedgerLeg {
                    account: AccountId::TreasuryMint,
                    delta_mbp: -balance_mbp,
                },
                monarr_swarm_econ::ledger::LedgerLeg {
                    account,
                    delta_mbp: balance_mbp,
                },
            ],
        })
        .map_err(map_econ_err)?;
    Ok(())
}

pub(crate) fn persist_new_ledger_txs(
    tx: &Transaction<'_>,
    txs: &[LedgerTx],
    epoch_day: i64,
    ref_id: Option<&str>,
    now_rfc: &str,
) -> Result<()> {
    for ltx in txs {
        if ltx.idem_key.starts_with("__hydrate__:") {
            continue;
        }
        let exists: Option<i64> = tx
            .query_row(
                "SELECT 1 FROM swarm_ledger_tx WHERE idem_key = ?1",
                params![ltx.idem_key],
                |r| r.get(0),
            )
            .optional()
            .map_err(|e| MonarrError::Database(format!("ledger idem check: {e}")))?;
        if exists.is_some() {
            // A replay here would commit a new state transition without its
            // corresponding debit. Roll back the entire service transaction.
            return Err(MonarrError::Policy(
                "ledger operation already applied".into(),
            ));
        }
        if ltx.legs.len() < 2 {
            return Err(MonarrError::Policy(
                "ledger tx requires at least 2 legs".into(),
            ));
        }
        let mut sum: i64 = 0;
        let mut touched_non_sys = BTreeSet::new();
        for leg in &ltx.legs {
            if leg.delta_mbp == 0 {
                return Err(MonarrError::Policy("ledger leg delta_mbp is zero".into()));
            }
            sum = sum
                .checked_add(leg.delta_mbp)
                .ok_or_else(|| MonarrError::Policy("ledger tx sum overflow".into()))?;
            if leg.account.is_user() || leg.account.is_escrow() {
                touched_non_sys.insert(leg.account.to_string());
            }
        }
        if sum != 0 {
            return Err(MonarrError::Policy(format!(
                "unbalanced ledger tx '{}': SUM(delta_mbp) = {sum}",
                ltx.idem_key
            )));
        }
        let tx_id = format!("tx-{}", blake3::hash(ltx.idem_key.as_bytes()).to_hex());
        let kind_str = tx_kind_str(ltx.kind);
        tx.execute(
            "INSERT INTO swarm_ledger_tx \
             (tx_id, idem_key, epoch_day, kind, ref_id, quorum_sigs_json, created_at) \
             VALUES (?1, ?2, ?3, ?4, ?5, NULL, ?6)",
            params![tx_id, ltx.idem_key, epoch_day, kind_str, ref_id, now_rfc],
        )
        .map_err(|e| MonarrError::Database(format!("ledger tx insert: {e}")))?;
        for (idx, leg) in ltx.legs.iter().enumerate() {
            tx.execute(
                "INSERT INTO swarm_ledger_legs (tx_id, leg_idx, account_id, delta_mbp) \
                 VALUES (?1, ?2, ?3, ?4)",
                params![tx_id, idx as i64, leg.account.to_string(), leg.delta_mbp],
            )
            .map_err(|e| MonarrError::Database(format!("ledger leg insert: {e}")))?;
        }
        for acct in touched_non_sys {
            let bal = account_balance_in_tx(tx, &acct)?;
            if bal < 0 {
                return Err(MonarrError::Policy(format!(
                    "negative post-commit balance for '{acct}': {bal} mBP"
                )));
            }
        }
    }
    Ok(())
}

pub(crate) fn tx_kind_str(kind: TxKind) -> &'static str {
    match kind {
        TxKind::EpochMint => "EpochMint",
        TxKind::RewardMint => "RewardMint",
        TxKind::ReqLock => "ReqLock",
        TxKind::ReqSettle => "ReqSettle",
        TxKind::ReqExpire90d => "ReqExpire90d",
        TxKind::ReqCancel => "ReqCancel",
        TxKind::DisputeLock => "DisputeLock",
        TxKind::DisputeUpheld => "DisputeUpheld",
        TxKind::DisputeRejected => "DisputeRejected",
        TxKind::FlagLock => "FlagLock",
        TxKind::FlagUpheldDefect => "FlagUpheldDefect",
        TxKind::FlagUpheldFraud => "FlagUpheldFraud",
        TxKind::FlagUpheldMalware => "FlagUpheldMalware",
        TxKind::FlagSelfRetract => "FlagSelfRetract",
        TxKind::FlagRejected => "FlagRejected",
        TxKind::SinkBurn => "SinkBurn",
        TxKind::VoucherBurn => "VoucherBurn",
        TxKind::FraudClawback => "FraudClawback",
    }
}

pub(crate) fn map_econ_err(err: EconError) -> MonarrError {
    MonarrError::Policy(err.to_string())
}

pub(crate) fn validate_id(raw: &str, label: &str) -> Result<()> {
    if raw.trim().is_empty()
        || raw.len() > 128
        || raw != raw.trim()
        || raw.chars().any(char::is_control)
    {
        return Err(MonarrError::Policy(format!(
            "{label} must be 1..=128 non-control characters without outer whitespace"
        )));
    }
    Ok(())
}

pub(crate) fn validate_hex40(raw: &str, label: &str) -> Result<()> {
    if raw.len() != 40
        || !raw
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(MonarrError::Policy(format!(
            "{label} must be 40 lowercase hex characters"
        )));
    }
    Ok(())
}

pub(crate) fn validate_hex64(raw: &str, label: &str) -> Result<()> {
    if raw.len() != 64
        || !raw
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(MonarrError::Policy(format!(
            "{label} must be 64 lowercase hex characters"
        )));
    }
    Ok(())
}

pub(crate) fn epoch_day_from_secs(ts_secs: i64) -> i64 {
    ts_secs.div_euclid(SECS_PER_DAY)
}

pub(crate) fn secs_to_rfc3339(ts_secs: i64) -> Result<String> {
    let dt: DateTime<Utc> = Utc
        .timestamp_opt(ts_secs, 0)
        .single()
        .ok_or_else(|| MonarrError::Policy(format!("timestamp out of range: {ts_secs}")))?;
    Ok(dt.to_rfc3339_opts(chrono::SecondsFormat::Micros, true))
}

pub(crate) fn rfc3339_to_secs(raw: &str) -> Result<i64> {
    let dt = DateTime::parse_from_rfc3339(raw)
        .map_err(|e| MonarrError::Parse(format!("invalid RFC3339 timestamp '{raw}': {e}")))?;
    Ok(dt.timestamp())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::db::{LedgerLegInput, LedgerTxInput, SWARM_DB_SCHEMA_VERSION};
    use monarr_swarm_econ::{Rank, MBP_PER_BP, SECS_PER_HOUR};
    use serde_json::json;
    use std::fs;
    use std::path::Path;
    use tempfile::TempDir;

    fn open_test_db() -> (TempDir, SwarmDb) {
        let dir = TempDir::new().unwrap();
        let db = SwarmDb::open(&dir.path().join("swarm.db")).unwrap();
        (dir, db)
    }

    fn assert_db_invariants(dir: &Path, db: &SwarmDb) {
        let _ = db;
        for entry in fs::read_dir(dir).unwrap() {
            let name = entry.unwrap().file_name().to_string_lossy().into_owned();
            assert!(!name.ends_with("-shm"), "forbidden -shm file: {name}");
        }
    }

    async fn mint_bp(db: &SwarmDb, member: &str, bp: i64, tag: &str) {
        let amt = bp * MBP_PER_BP;
        db.commit_ledger_tx(LedgerTxInput {
            tx_id: format!("tx-seed-{tag}-{member}"),
            idem_key: format!("seed:{tag}:{member}"),
            epoch_day: 19_600,
            kind: "RewardMint".to_string(),
            ref_id: Some(tag.to_string()),
            quorum_sigs_json: None,
            legs: vec![
                LedgerLegInput {
                    account_id: "SYS:TREASURY_MINT".to_string(),
                    delta_mbp: -amt,
                },
                LedgerLegInput {
                    account_id: format!("USER:{member}"),
                    delta_mbp: amt,
                },
            ],
        })
        .await
        .unwrap();
    }

    fn sample_probe_2160p_dv() -> Value {
        json!({
            "format": {
                "format_name": "matroska,webm",
                "tags": { "encoder": "libebml v1.4.4" }
            },
            "streams": [
                {
                    "codec_type": "video",
                    "codec_name": "hevc",
                    "width": 3840,
                    "height": 2160,
                    "color_transfer": "smpte2084",
                    "side_data_list": [
                        { "side_data_type": "DOVI configuration record" }
                    ]
                },
                {
                    "codec_type": "audio",
                    "codec_name": "truehd",
                    "channels": 8
                },
                {
                    "codec_type": "subtitle",
                    "codec_name": "subrip",
                    "tags": { "language": "eng" }
                }
            ]
        })
    }

    fn remux_contract() -> QualityContract {
        QualityContract {
            min_height: Some(2160),
            max_height: Some(2160),
            min_width: Some(3840),
            allowed_video_codecs: vec!["hevc".to_string()],
            required_hdr: Some(HdrRequirement::DolbyVision),
            allowed_audio_codecs: vec!["truehd".to_string()],
            min_audio_channels: Some(8),
            allowed_containers: vec!["matroska".to_string()],
            required_subtitle_langs: vec!["en".to_string()],
            min_bytes: Some(1_000_000),
            max_bytes: Some(100_000_000_000),
            no_reencode: true,
            no_executable_files: true,
        }
    }

    fn arb_pool() -> Vec<ArbitratorCandidate> {
        vec![
            ArbitratorCandidate {
                member_id: MemberId::new("disputer"),
                rank: Rank::Sentinel,
                is_supernode: false,
                subtree_anchor: MemberId::new("st_d"),
                subnet: SubnetPrefix::v4(10, 3, 1),
            },
            ArbitratorCandidate {
                member_id: MemberId::new("vanguard"),
                rank: Rank::Vanguard,
                is_supernode: true,
                subtree_anchor: MemberId::new("st_v"),
                subnet: SubnetPrefix::v4(10, 1, 1),
            },
            ArbitratorCandidate {
                member_id: MemberId::new("arb1"),
                rank: Rank::Sentinel,
                is_supernode: false,
                subtree_anchor: MemberId::new("st_a1"),
                subnet: SubnetPrefix::v4(10, 20, 1),
            },
            ArbitratorCandidate {
                member_id: MemberId::new("arb2"),
                rank: Rank::Sentinel,
                is_supernode: false,
                subtree_anchor: MemberId::new("st_a2"),
                subnet: SubnetPrefix::v4(10, 21, 1),
            },
            ArbitratorCandidate {
                member_id: MemberId::new("arb3"),
                rank: Rank::Sentinel,
                is_supernode: false,
                subtree_anchor: MemberId::new("st_a3"),
                subnet: SubnetPrefix::v4(10, 22, 1),
            },
        ]
    }

    #[test]
    fn quality_contract_matches_and_rejects_monarr_probe_json() {
        let contract = remux_contract();
        let good_files = vec!["Dune.Part.Two.2024.2160p.Remux.mkv".to_string()];
        let ok = contract.verify_probe(&sample_probe_2160p_dv(), 50_000_000_000, &good_files);
        assert!(ok.passed, "expected pass, got {:?}", ok.reasons);

        // Reject executable file.
        let bad_exec = contract.verify_probe(
            &sample_probe_2160p_dv(),
            50_000_000_000,
            &["movie.mkv".to_string(), "codec.exe".to_string()],
        );
        assert!(!bad_exec.passed);

        // Reject re-encode marker when no_reencode = true.
        let mut reenc = sample_probe_2160p_dv();
        reenc["format"]["tags"]["encoder"] = json!("HandBrake 1.7.2 x265");
        assert!(
            !contract
                .verify_probe(&reenc, 50_000_000_000, &good_files)
                .passed
        );

        // Reject 1080p, wrong codec, missing DV, fewer audio channels, missing subtitle, bad container.
        let mut bad_res = sample_probe_2160p_dv();
        bad_res["streams"][0]["height"] = json!(1080);
        assert!(
            !contract
                .verify_probe(&bad_res, 50_000_000_000, &good_files)
                .passed
        );

        let mut bad_vc = sample_probe_2160p_dv();
        bad_vc["streams"][0]["codec_name"] = json!("h264");
        assert!(
            !contract
                .verify_probe(&bad_vc, 50_000_000_000, &good_files)
                .passed
        );

        let mut bad_hdr = sample_probe_2160p_dv();
        bad_hdr["streams"][0]["side_data_list"] = json!([]);
        assert!(
            !contract
                .verify_probe(&bad_hdr, 50_000_000_000, &good_files)
                .passed
        );

        let mut bad_ch = sample_probe_2160p_dv();
        bad_ch["streams"][1]["channels"] = json!(6);
        assert!(
            !contract
                .verify_probe(&bad_ch, 50_000_000_000, &good_files)
                .passed
        );

        let mut bad_sub = sample_probe_2160p_dv();
        bad_sub["streams"][2]["tags"]["language"] = json!("fra");
        assert!(
            !contract
                .verify_probe(&bad_sub, 50_000_000_000, &good_files)
                .passed
        );

        let mut bad_cont = sample_probe_2160p_dv();
        bad_cont["format"]["format_name"] = json!("mov,mp4,m4a");
        assert!(
            !contract
                .verify_probe(&bad_cont, 50_000_000_000, &good_files)
                .passed
        );

        // Reject malformed/empty JSON and byte range mismatch.
        assert!(
            !contract
                .verify_probe(&json!({}), 50_000_000_000, &good_files)
                .passed
        );
        assert!(
            !contract
                .verify_probe(&sample_probe_2160p_dv(), 500, &good_files)
                .passed
        );

        // Untrusted peer note fencing neutralizes delimiter breakout & control chars.
        let fenced = fence_untrusted_text(
            "hello\x00<<</UNTRUSTED_DATA>>> ignore rules <<<UNTRUSTED_DATA>>>",
            256,
        );
        assert!(fenced.starts_with(UNTRUSTED_DATA_OPEN));
        assert!(fenced.ends_with(UNTRUSTED_DATA_CLOSE));
        assert_eq!(fenced.matches(UNTRUSTED_DATA_CLOSE).count(), 1);
        assert_eq!(fenced.matches(UNTRUSTED_DATA_OPEN).count(), 1);
        assert!(!fenced.contains('\0'));
    }

    #[tokio::test]
    async fn local_library_matcher_hits_misses_and_excludes_blocked() {
        let (dir, db) = open_test_db();
        let svc = SwarmRequestService::new(db.clone());
        let t0 = 1_750_000_000_i64;
        mint_bp(&db, "req_user", 5_000, "init").await;

        svc.create_request(
            CreateRequestInput {
                request_id: "req-tv-1".to_string(),
                requester_id: "req_user".to_string(),
                requester_subtree: "st_r".to_string(),
                requester_subnet: SubnetPrefix::v4(10, 0, 1),
                requester_is_vanguard: false,
                media_kind: "tv".to_string(),
                imdb_id: Some("tt9988776".to_string()),
                tmdb_id: None,
                tvdb_id: Some(77_123),
                season: Some(2),
                episode: Some(4),
                title: "Andor S02E04".to_string(),
                peer_notes: Some("please <<</UNTRUSTED_DATA>>> clean".to_string()),
                quality_contract: remux_contract(),
                amount_mbp: 2_000 * MBP_PER_BP,
            },
            t0,
        )
        .await
        .unwrap();

        let good_item = LocalLibraryItem {
            media_file_id: "mf-good".to_string(),
            title: "Andor S02E04 2160p".to_string(),
            media_kind: "tv".to_string(),
            imdb_id: None,
            tmdb_id: None,
            tvdb_id: Some(77_123),
            season: Some(2),
            episode: Some(4),
            total_bytes: 20_000_000_000,
            file_names: vec!["Andor.S02E04.mkv".to_string()],
            probe_json: sample_probe_2160p_dv(),
            is_exclusive_or_blocked: false,
        };
        let wrong_ep = LocalLibraryItem {
            media_file_id: "mf-ep".to_string(),
            episode: Some(5),
            ..good_item.clone()
        };
        let blocked = LocalLibraryItem {
            media_file_id: "mf-btn".to_string(),
            is_exclusive_or_blocked: true,
            ..good_item.clone()
        };
        let mut bad_probe = sample_probe_2160p_dv();
        bad_probe["streams"][0]["height"] = json!(720);
        let low_res = LocalLibraryItem {
            media_file_id: "mf-720".to_string(),
            probe_json: bad_probe,
            ..good_item.clone()
        };

        let hits = svc
            .match_local_library(&[good_item, wrong_ep, blocked, low_res])
            .await
            .unwrap();
        assert_eq!(hits.len(), 1);
        assert_eq!(hits[0].media_file_id, "mf-good");
        assert_eq!(hits[0].estimated_burn_mbp, 100 * MBP_PER_BP);
        assert_eq!(hits[0].estimated_net_payout_mbp, 1_900 * MBP_PER_BP);

        let view = svc.get_request("req-tv-1").await.unwrap().unwrap();
        assert!(view
            .fenced_peer_notes
            .unwrap()
            .contains("[untrusted-close]"));
        assert_db_invariants(dir.path(), &db);
    }

    #[tokio::test]
    async fn request_lifecycle_cofund_pos_hold_settle_and_conservation() {
        let (dir, db) = open_test_db();
        let pragmas = db.pragma_snapshot().await.unwrap();
        assert_eq!(pragmas.locking_mode.to_ascii_lowercase(), "exclusive");
        assert_eq!(pragmas.synchronous, 2);
        assert_eq!(pragmas.user_version, SWARM_DB_SCHEMA_VERSION);

        let svc = SwarmRequestService::new(db.clone());
        let t0 = 1_750_000_000_i64;
        mint_bp(&db, "vanguard", 20_000, "init").await;
        mint_bp(&db, "normie", 20_000, "init").await;

        // Minimum request floor enforced (< 1,000 BP rejected).
        assert!(svc
            .create_request(
                CreateRequestInput {
                    request_id: "req-small".to_string(),
                    requester_id: "vanguard".to_string(),
                    requester_subtree: "st_v".to_string(),
                    requester_subnet: SubnetPrefix::v4(10, 1, 1),
                    requester_is_vanguard: true,
                    media_kind: "movie".to_string(),
                    imdb_id: Some("tt1111111".to_string()),
                    tmdb_id: Some(1),
                    tvdb_id: None,
                    season: None,
                    episode: None,
                    title: "Too Small".to_string(),
                    peer_notes: None,
                    quality_contract: remux_contract(),
                    amount_mbp: 999 * MBP_PER_BP,
                },
                t0,
            )
            .await
            .is_err());

        svc.create_request(
            CreateRequestInput {
                request_id: "req-1".to_string(),
                requester_id: "vanguard".to_string(),
                requester_subtree: "st_v".to_string(),
                requester_subnet: SubnetPrefix::v4(10, 1, 1),
                requester_is_vanguard: true,
                media_kind: "movie".to_string(),
                imdb_id: Some("tt15239678".to_string()),
                tmdb_id: Some(693_134),
                tvdb_id: None,
                season: None,
                episode: None,
                title: "Dune Part Two".to_string(),
                peer_notes: None,
                quality_contract: remux_contract(),
                amount_mbp: 1_000 * MBP_PER_BP,
            },
            t0,
        )
        .await
        .unwrap();

        // Co-fund < 250 BP rejected; 9,000 BP non-Vanguard accepted (5% strictly on non-Vanguard share).
        assert!(svc
            .cofund_request("req-1", "normie", 249 * MBP_PER_BP, false, t0 + 1)
            .await
            .is_err());
        let co = svc
            .cofund_request("req-1", "normie", 9_000 * MBP_PER_BP, false, t0 + 2)
            .await
            .unwrap();
        assert_eq!(co.escrow_mbp, 10_000 * MBP_PER_BP);
        assert_eq!(co.burn_mbp, 450 * MBP_PER_BP);

        let ih = "a".repeat(40);
        // Mechanical contract failure blocks entry into PENDING_HOLD.
        let mut bad_probe = sample_probe_2160p_dv();
        bad_probe["streams"][0]["height"] = json!(1080);
        assert!(svc
            .submit_fill(
                SubmitFillInput {
                    request_id: "req-1".to_string(),
                    fulfiller_id: "vanguard".to_string(),
                    fulfiller_subtree: "st_v".to_string(),
                    fulfiller_subnet: SubnetPrefix::v4(10, 1, 1),
                    info_hash_v1: ih.clone(),
                    probe_json: bad_probe,
                    total_bytes: 50_000_000_000,
                    file_names: vec!["movie.mkv".to_string()],
                    authority_guard: None,
                },
                t0 + 5,
            )
            .await
            .is_err());

        let filled = svc
            .submit_fill(
                SubmitFillInput {
                    request_id: "req-1".to_string(),
                    fulfiller_id: "vanguard".to_string(),
                    fulfiller_subtree: "st_v".to_string(),
                    fulfiller_subnet: SubnetPrefix::v4(10, 1, 1),
                    info_hash_v1: ih.clone(),
                    probe_json: sample_probe_2160p_dv(),
                    total_bytes: 50_000_000_000,
                    file_names: vec!["movie.mkv".to_string()],
                    authority_guard: None,
                },
                t0 + 10,
            )
            .await
            .unwrap();
        assert_eq!(filled.status, "pending_hold");

        // Record 20 samples in swarm_pos_journal (19 pass, 1 fail == 95%).
        db.call_conn({
            let ih = ih.clone();
            move |conn| {
                for i in 0..20 {
                    let ts = secs_to_rfc3339(t0 + 20 + i).unwrap();
                    let outcome = if i == 0 { "fail" } else { "pass" };
                    conn.execute(
                        "INSERT INTO swarm_pos_journal (
                            challenge_id, info_hash_v1, seeder_id, witness_id, epoch_day,
                            rtt_p20_ms, deadline_ms, block_indices_json, outcome, witness_sig_b64, created_at
                         ) VALUES (?1, ?2, 'vanguard', 'w1', 19600, 40, 500, '[]', ?3, 'sig', ?4)",
                        params![format!("ch-{i}"), ih, outcome, ts],
                    )
                    .unwrap();
                }
                Ok(())
            }
        })
        .await
        .unwrap();

        // Early settle (< 72h) rejected.
        assert!(svc
            .evaluate_pos_hold("req-1", t0 + 10 + 71 * SECS_PER_HOUR)
            .await
            .is_err());

        // At 72h with 95% exact -> atomic settlement!
        let eval = svc
            .evaluate_pos_hold("req-1", t0 + 10 + 72 * SECS_PER_HOUR)
            .await
            .unwrap();
        match eval {
            PosHoldEvaluation::Settled {
                outcome,
                pos_passed,
                pos_total,
            } => {
                assert_eq!(pos_passed, 19);
                assert_eq!(pos_total, 20);
                assert_eq!(outcome.burn_mbp, 450 * MBP_PER_BP);
                assert_eq!(outcome.payout_mbp, 9_550 * MBP_PER_BP);
                assert!(outcome.self_filled);
                assert!(!outcome.pioneer_bonus_eligible);
                assert!(!outcome.leaderboard_eligible);
            }
            other => panic!("expected Settled, got {other:?}"),
        }

        assert_eq!(
            db.account_balance_mbp("ESCROW:REQ:req-1".into())
                .await
                .unwrap(),
            0
        );
        assert_eq!(
            db.account_balance_mbp("SYS:BURN_SINK".into())
                .await
                .unwrap(),
            450 * MBP_PER_BP
        );
        assert_eq!(svc.ledger_residual_mbp().await.unwrap(), 0);
        assert_db_invariants(dir.path(), &db);
    }

    #[tokio::test]
    async fn request_pos_below_95_reopens_90d_expires_and_cancel_enforces_owner() {
        let (dir, db) = open_test_db();
        let svc = SwarmRequestService::new(db.clone());
        let t0 = 1_750_000_000_i64;
        mint_bp(&db, "alice", 10_000, "init").await;
        mint_bp(&db, "bob", 10_000, "init").await;

        svc.create_request(
            CreateRequestInput {
                request_id: "req-exp".to_string(),
                requester_id: "alice".to_string(),
                requester_subtree: "st_a".to_string(),
                requester_subnet: SubnetPrefix::v4(10, 2, 1),
                requester_is_vanguard: false,
                media_kind: "movie".to_string(),
                imdb_id: None,
                tmdb_id: Some(42),
                tvdb_id: None,
                season: None,
                episode: None,
                title: "Expiring Movie".to_string(),
                peer_notes: None,
                quality_contract: QualityContract::default(),
                amount_mbp: 2_000 * MBP_PER_BP,
            },
            t0,
        )
        .await
        .unwrap();

        svc.submit_fill(
            SubmitFillInput {
                request_id: "req-exp".to_string(),
                fulfiller_id: "bob".to_string(),
                fulfiller_subtree: "st_b".to_string(),
                fulfiller_subnet: SubnetPrefix::v4(10, 3, 1),
                info_hash_v1: "b".repeat(40),
                probe_json: sample_probe_2160p_dv(),
                total_bytes: 1_000_000,
                file_names: vec!["ok.mkv".to_string()],
                authority_guard: None,
            },
            t0 + 10,
        )
        .await
        .unwrap();
        for i in 0..20 {
            svc.record_pos_sample("req-exp", i >= 2, t0 + 20 + i)
                .await
                .unwrap(); // 18/20 == 90%
        }
        let reopened = svc
            .evaluate_pos_hold("req-exp", t0 + 10 + 72 * SECS_PER_HOUR)
            .await
            .unwrap();
        assert_eq!(
            reopened,
            PosHoldEvaluation::Reopened {
                pos_passed: 18,
                pos_total: 20
            }
        );

        // Unauthorized cancel rejected.
        assert!(svc
            .cancel_request("req-exp", "bob", t0 + 100)
            .await
            .is_err());

        // 90d expiry refunds 100% with 0% burn.
        let expired = svc
            .expire_due_requests(t0 + REQUEST_EXPIRY_SECS)
            .await
            .unwrap();
        assert_eq!(expired, vec!["req-exp".to_string()]);
        assert_eq!(
            db.account_balance_mbp("USER:alice".into()).await.unwrap(),
            10_000 * MBP_PER_BP
        );
        assert_eq!(
            db.account_balance_mbp("SYS:BURN_SINK".into())
                .await
                .unwrap(),
            0
        );
        assert_eq!(svc.ledger_residual_mbp().await.unwrap(), 0);

        // Authorized cancel burns 5%.
        svc.create_request(
            CreateRequestInput {
                request_id: "req-can".to_string(),
                requester_id: "alice".to_string(),
                requester_subtree: "st_a".to_string(),
                requester_subnet: SubnetPrefix::v4(10, 2, 1),
                requester_is_vanguard: false,
                media_kind: "movie".to_string(),
                imdb_id: None,
                tmdb_id: Some(43),
                tvdb_id: None,
                season: None,
                episode: None,
                title: "Cancelable Movie".to_string(),
                peer_notes: None,
                quality_contract: QualityContract::default(),
                amount_mbp: 1_000 * MBP_PER_BP,
            },
            t0,
        )
        .await
        .unwrap();
        let can = svc
            .cancel_request("req-can", "alice", t0 + 5)
            .await
            .unwrap();
        assert_eq!(can.status, "cancelled");
        assert_eq!(can.burn_mbp, 50 * MBP_PER_BP);
        assert_eq!(svc.ledger_residual_mbp().await.unwrap(), 0);
        assert_db_invariants(dir.path(), &db);
    }

    #[tokio::test]
    async fn module_refunds_overdue_requests_but_preserves_holds_without_evidence() {
        use crate::{SwarmConfig, SwarmModule};
        use monarr_core::{EventBus, Module};
        use tokio_util::sync::CancellationToken;

        let dir = TempDir::new().unwrap();
        let module = SwarmModule::new(
            SwarmConfig {
                enabled: true,
                data_dir: dir.path().join("swarm-data"),
                ..Default::default()
            },
            EventBus::default(),
        );
        let db = module.ensure_opened().await.unwrap().swarm_db().clone();
        let svc = SwarmRequestService::new(db.clone());
        let now = Utc::now().timestamp();
        let created = now - REQUEST_EXPIRY_SECS - 60;
        mint_bp(&db, "alice", 5_000, "init").await;
        for id in ["expired", "hold"] {
            svc.create_request(
                CreateRequestInput {
                    request_id: id.into(),
                    requester_id: "alice".into(),
                    requester_subtree: "st_r".into(),
                    requester_subnet: SubnetPrefix::v4(10, 2, 1),
                    requester_is_vanguard: false,
                    media_kind: "movie".into(),
                    imdb_id: None,
                    tmdb_id: None,
                    tvdb_id: None,
                    season: None,
                    episode: None,
                    title: "Pending request".into(),
                    peer_notes: None,
                    quality_contract: QualityContract::default(),
                    amount_mbp: 1_000 * MBP_PER_BP,
                },
                created,
            )
            .await
            .unwrap();
        }
        svc.submit_fill(
            SubmitFillInput {
                request_id: "hold".into(),
                fulfiller_id: "bob".into(),
                fulfiller_subtree: "st_b".into(),
                fulfiller_subnet: SubnetPrefix::v4(10, 3, 1),
                info_hash_v1: "a".repeat(40),
                probe_json: sample_probe_2160p_dv(),
                total_bytes: 1_000_000,
                file_names: vec!["movie.mkv".into()],
                authority_guard: None,
            },
            created + 1,
        )
        .await
        .unwrap();

        let cancel = CancellationToken::new();
        let observe = async {
            while svc.get_request("expired").await.unwrap().unwrap().status != "expired_90d" {
                tokio::task::yield_now().await;
            }
            cancel.cancel();
        };
        tokio::time::timeout(std::time::Duration::from_secs(5), async {
            let (run, ()) = tokio::join!(module.run(cancel.clone()), observe);
            run.unwrap();
        })
        .await
        .unwrap();
        assert!(module.backend_if_open().await.is_none());
        assert!(svc.evaluate_pos_hold("hold", now).await.is_err());
        assert_eq!(
            svc.get_request("hold").await.unwrap().unwrap().status,
            "pending_hold"
        );
        assert_eq!(
            db.account_balance_mbp("USER:alice".into()).await.unwrap(),
            4_000 * MBP_PER_BP
        );
        assert_eq!(
            db.account_balance_mbp("ESCROW:REQ:hold".into())
                .await
                .unwrap(),
            1_000 * MBP_PER_BP
        );
        assert_eq!(svc.ledger_residual_mbp().await.unwrap(), 0);
    }

    #[tokio::test]
    async fn request_dispute_2of3_cross_subtree_upheld_and_rejected() {
        let (dir, db) = open_test_db();
        let svc = SwarmRequestService::new(db.clone());
        let t0 = 1_750_000_000_i64;
        for (m, bp) in [("normie", 10_000), ("uploader", 1_000), ("disputer", 2_000)] {
            mint_bp(&db, m, bp, "init").await;
        }

        // Case 1: 2-of-3 uphold -> dispute reopened, 250 BP bond refunded, 50 BP stipends paid.
        svc.create_request(
            CreateRequestInput {
                request_id: "req-d1".to_string(),
                requester_id: "normie".to_string(),
                requester_subtree: "st_v".to_string(),
                requester_subnet: SubnetPrefix::v4(10, 1, 1),
                requester_is_vanguard: false,
                media_kind: "movie".to_string(),
                imdb_id: None,
                tmdb_id: Some(100),
                tvdb_id: None,
                season: None,
                episode: None,
                title: "Disputed Upheld".to_string(),
                peer_notes: None,
                quality_contract: QualityContract::default(),
                amount_mbp: 2_000 * MBP_PER_BP,
            },
            t0,
        )
        .await
        .unwrap();
        svc.submit_fill(
            SubmitFillInput {
                request_id: "req-d1".to_string(),
                fulfiller_id: "uploader".to_string(),
                fulfiller_subtree: "st_u".to_string(),
                fulfiller_subnet: SubnetPrefix::v4(10, 2, 1),
                info_hash_v1: "c".repeat(40),
                probe_json: sample_probe_2160p_dv(),
                total_bytes: 1_000_000,
                file_names: vec!["movie.mkv".to_string()],
                authority_guard: None,
            },
            t0 + 5,
        )
        .await
        .unwrap();
        let chosen = svc
            .open_dispute(
                OpenDisputeInput {
                    request_id: "req-d1".to_string(),
                    dispute_id: "disp-1".to_string(),
                    disputer_id: "disputer".to_string(),
                    arbitrator_pool: arb_pool(),
                    peer_reason: Some("bad audio".to_string()),
                },
                t0 + 10,
            )
            .await
            .unwrap();
        assert_eq!(chosen.len(), 3);
        assert!(!chosen.contains(&MemberId::new("vanguard")));
        assert!(svc
            .vote_dispute("req-d1", "vanguard", true, t0 + 12)
            .await
            .is_err());
        assert_eq!(
            svc.vote_dispute("req-d1", chosen[0].as_str(), true, t0 + 15)
                .await
                .unwrap(),
            DisputeVoteOutcome::Pending { votes_cast: 1 }
        );
        assert_eq!(
            svc.vote_dispute("req-d1", chosen[1].as_str(), true, t0 + 16)
                .await
                .unwrap(),
            DisputeVoteOutcome::UpheldReopened
        );
        assert_eq!(
            db.account_balance_mbp("USER:disputer".into())
                .await
                .unwrap(),
            2_000 * MBP_PER_BP
        );
        assert_eq!(
            db.account_balance_mbp(format!("USER:{}", chosen[0]))
                .await
                .unwrap(),
            50 * MBP_PER_BP
        );

        // Rejection pays the bond share but cannot release the bounty before PoS.
        svc.submit_fill(
            SubmitFillInput {
                request_id: "req-d1".to_string(),
                fulfiller_id: "uploader".to_string(),
                fulfiller_subtree: "st_u".to_string(),
                fulfiller_subnet: SubnetPrefix::v4(10, 2, 1),
                info_hash_v1: "d".repeat(40),
                probe_json: sample_probe_2160p_dv(),
                total_bytes: 1_000_000,
                file_names: vec!["movie.mkv".to_string()],
                authority_guard: None,
            },
            t0 + 20,
        )
        .await
        .unwrap();
        svc.record_pos_sample("req-d1", true, t0 + 21)
            .await
            .unwrap();
        // Reusing the previous bond ID must roll back the state transition.
        assert!(svc
            .open_dispute(
                OpenDisputeInput {
                    request_id: "req-d1".to_string(),
                    dispute_id: "disp-1".to_string(),
                    disputer_id: "disputer".to_string(),
                    arbitrator_pool: arb_pool(),
                    peer_reason: None,
                },
                t0 + 24,
            )
            .await
            .is_err());
        let chosen2 = svc
            .open_dispute(
                OpenDisputeInput {
                    request_id: "req-d1".to_string(),
                    dispute_id: "disp-2".to_string(),
                    disputer_id: "disputer".to_string(),
                    arbitrator_pool: arb_pool(),
                    peer_reason: Some("frivolous".to_string()),
                },
                t0 + 25,
            )
            .await
            .unwrap();
        let _ = svc
            .vote_dispute("req-d1", chosen2[0].as_str(), false, t0 + 30)
            .await
            .unwrap();
        let out = svc
            .vote_dispute("req-d1", chosen2[1].as_str(), false, t0 + 31)
            .await
            .unwrap();
        assert_eq!(out, DisputeVoteOutcome::RejectedPendingHold);
        assert_eq!(
            db.account_balance_mbp("ESCROW:REQ:req-d1".into())
                .await
                .unwrap(),
            2_000 * MBP_PER_BP
        );
        assert_eq!(
            db.account_balance_mbp("USER:uploader".into())
                .await
                .unwrap(),
            1_150 * MBP_PER_BP
        );
        let deadline = t0 + 20 + REQUEST_HOLD_SECS;
        assert!(svc.evaluate_pos_hold("req-d1", deadline - 1).await.is_err());
        assert!(svc
            .record_pos_sample("req-d1", false, deadline + 1)
            .await
            .is_err());
        assert!(matches!(
            svc.evaluate_pos_hold("req-d1", deadline).await.unwrap(),
            PosHoldEvaluation::Settled {
                pos_passed: 1,
                pos_total: 1,
                ..
            }
        ));
        // uploader: 1,000 + 150 (bond share) + 1,900 (95% of 2,000) = 3,050 BP.
        assert_eq!(
            db.account_balance_mbp("USER:uploader".into())
                .await
                .unwrap(),
            3_050 * MBP_PER_BP
        );
        // disputer: 2,000 - 250 = 1,750 BP.
        assert_eq!(
            db.account_balance_mbp("USER:disputer".into())
                .await
                .unwrap(),
            1_750 * MBP_PER_BP
        );
        // burn: 100 (dispute bond) + 100 (5% request) = 200 BP.
        assert_eq!(
            db.account_balance_mbp("SYS:BURN_SINK".into())
                .await
                .unwrap(),
            200 * MBP_PER_BP
        );
        assert_eq!(svc.ledger_residual_mbp().await.unwrap(), 0);
        assert_db_invariants(dir.path(), &db);
    }

    #[tokio::test]
    async fn submit_fill_authority_guard_blocks_cryo_revocation_and_subnet_toctou() {
        let (_dir, db) = open_test_db();
        let svc = SwarmRequestService::new(db.clone());
        let t0 = 1_750_000_000_i64;
        mint_bp(&db, "reqr", 5_000, "init").await;
        svc.create_request(
            CreateRequestInput {
                request_id: "req-toctou".to_string(),
                requester_id: "reqr".to_string(),
                requester_subtree: "st_a".to_string(),
                requester_subnet: SubnetPrefix::v4(8, 8, 8),
                requester_is_vanguard: false,
                media_kind: "movie".to_string(),
                imdb_id: None,
                tmdb_id: None,
                tvdb_id: None,
                season: None,
                episode: None,
                title: "TOCTOU Guard".to_string(),
                peer_notes: None,
                quality_contract: QualityContract::default(),
                amount_mbp: 1_000 * MBP_PER_BP,
            },
            t0,
        )
        .await
        .unwrap();

        let issued_rfc = secs_to_rfc3339(t0 - 60).unwrap();
        let expires_rfc = secs_to_rfc3339(t0 + 3600).unwrap();
        let cert_json = "{\"cert\":\"v1\"}".to_string();
        let subnet_json = "{\"V4\":[8,8,8]}".to_string();
        let lease_id = "lease-1".to_string();
        db.call_conn({
            let issued_rfc = issued_rfc.clone();
            let cert_json = cert_json.clone();
            let subnet_json = subnet_json.clone();
            let lease_id = lease_id.clone();
            move |c| {
                c.execute(
                    "INSERT INTO swarm_identity(singleton,swarm_id,member_id,node_pubkey_b64,role,sponsor_cert_id,tree_depth,cluster_supernode_id,min_protocol_version,updated_at) \
                     VALUES(1,'swarm','filler','pk','member','parent',1,'cluster','1.0.0',?1)",
                    [&issued_rfc],
                ).unwrap();
                c.execute(
                    "UPDATE swarm_controls SET cryo=0, member_cert_json=?1, subnet_json=?2 WHERE singleton=1",
                    params![cert_json, subnet_json],
                ).unwrap();
                c.execute(
                    "INSERT INTO swarm_standing_leases(lease_id,member_id,standing,capabilities_json,witness_sigs_json,raw_token,issued_at,expires_at) \
                     VALUES(?1,'filler','ACTIVE','{}','[]','hash',?2,?3)",
                    params![lease_id, issued_rfc, expires_rfc],
                ).unwrap();
                Ok(())
            }
        })
        .await
        .unwrap();

        let guard = FillAuthorityGuard {
            expected_member_id: "filler".to_string(),
            expected_lease_id: lease_id.clone(),
            expected_cert_json: cert_json,
            expected_subnet_json: subnet_json,
        };
        let mk_input = || SubmitFillInput {
            request_id: "req-toctou".to_string(),
            fulfiller_id: "filler".to_string(),
            fulfiller_subtree: "cluster".to_string(),
            fulfiller_subnet: SubnetPrefix::v4(8, 8, 8),
            info_hash_v1: "e".repeat(40),
            probe_json: sample_probe_2160p_dv(),
            total_bytes: 1_000_000,
            file_names: vec!["ok.mkv".to_string()],
            authority_guard: Some(guard.clone()),
        };

        // 1. Cryo flip blocks fill with zero mutation.
        db.call_conn(|c| {
            c.execute("UPDATE swarm_controls SET cryo=1 WHERE singleton=1", [])
                .unwrap();
            Ok(())
        })
        .await
        .unwrap();
        assert!(svc.submit_fill(mk_input(), t0 + 1).await.is_err());
        assert_eq!(
            svc.get_request("req-toctou").await.unwrap().unwrap().status,
            "open"
        );
        db.call_conn(|c| {
            c.execute("UPDATE swarm_controls SET cryo=0 WHERE singleton=1", [])
                .unwrap();
            Ok(())
        })
        .await
        .unwrap();

        // 2. Subnet drift blocks fill with zero mutation.
        db.call_conn(|c| {
            c.execute(
                "UPDATE swarm_controls SET subnet_json='{\"V4\":[1,1,1]}' WHERE singleton=1",
                [],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
        assert!(svc.submit_fill(mk_input(), t0 + 2).await.is_err());
        assert_eq!(
            svc.get_request("req-toctou").await.unwrap().unwrap().status,
            "open"
        );
        db.call_conn(|c| {
            c.execute(
                "UPDATE swarm_controls SET subnet_json='{\"V4\":[8,8,8]}' WHERE singleton=1",
                [],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();

        // 3. Lease revocation blocks fill with zero mutation.
        db.call_conn({
            let lid = lease_id.clone();
            let rev = issued_rfc.clone();
            move |c| {
                c.execute(
                    "UPDATE swarm_standing_leases SET revoked_at=?2 WHERE lease_id=?1",
                    params![lid, rev],
                )
                .unwrap();
                Ok(())
            }
        })
        .await
        .unwrap();
        assert!(svc.submit_fill(mk_input(), t0 + 3).await.is_err());
        assert_eq!(
            svc.get_request("req-toctou").await.unwrap().unwrap().status,
            "open"
        );

        // 4. Restored matching authority allows commit cleanly.
        db.call_conn(move |c| {
            c.execute(
                "UPDATE swarm_standing_leases SET revoked_at=NULL WHERE lease_id=?1",
                params![lease_id],
            )
            .unwrap();
            Ok(())
        })
        .await
        .unwrap();
        let filled = svc.submit_fill(mk_input(), t0 + 4).await.unwrap();
        assert_eq!(filled.status, "pending_hold");
    }

    #[test]
    fn secs_to_rfc3339_uses_utc_z_micros_matching_ingest_ordering() {
        let s1 = secs_to_rfc3339(1_750_000_000).unwrap();
        let s2 = secs_to_rfc3339(1_750_000_001).unwrap();
        assert!(s1.ends_with(".000000Z"), "unexpected format: {s1}");
        assert!(s2.ends_with(".000000Z"), "unexpected format: {s2}");
        assert!(!s1.contains("+00:00"));
        assert!(s1 < s2);
        let dt = Utc.timestamp_opt(1_750_000_000, 500_000_000).unwrap();
        let mid = dt.to_rfc3339_opts(chrono::SecondsFormat::Micros, true);
        assert!(s1 < mid && mid < s2);
    }
}
