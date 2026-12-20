//! Bounded O(1) middle-frame integrity verification for FLAC, MP3, and Ogg/Opus audio streams.
//!
//! Catches truncated, sparse, or zero-filled file interiors that pass header-only checks without
//! loading the whole file into memory.

use std::fmt;
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

const PREFIX_SCAN_BYTES: usize = 64 * 1024;
const MIDPOINT_WINDOW_BYTES: usize = 128 * 1024;
const MAX_OGG_PAGE_BYTES: usize = 27 + 255 + 255 * 255;
const MIN_ZERO_FILL_REJECT_RUN: usize = 4096;
const ZERO_FILL_SCAN_RADIUS: usize = 8192;
const MAX_OGG_CORRUPT_CAPTURES: usize = 8;
const MAX_OGG_CRC_BYTES: usize = 2 * MIDPOINT_WINDOW_BYTES;

/// Supported audio container/codec kinds for O(1) middle-frame verification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MiddleFrameCodec {
    Flac,
    Mp3,
    OggOpus,
}

/// Verified middle-frame probe proof returned on success.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MiddleFrameProof {
    pub codec: MiddleFrameCodec,
    pub file_len: u64,
    pub audio_start_offset: u64,
    pub verified_offset: u64,
    pub consecutive_frames_verified: usize,
}

/// Failure modes returned by [`verify_audio_middle_frame`].
#[derive(Debug)]
pub enum MiddleFrameError {
    Io(io::Error),
    UnsupportedFormat(&'static str),
    CorruptHeader(&'static str),
    CorruptOrZeroFilledMiddle(&'static str),
}

impl fmt::Display for MiddleFrameError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "audio middle-frame I/O error: {e}"),
            Self::UnsupportedFormat(msg) => write!(f, "unsupported audio format: {msg}"),
            Self::CorruptHeader(msg) => write!(f, "corrupt audio header: {msg}"),
            Self::CorruptOrZeroFilledMiddle(msg) => {
                write!(f, "corrupt or zero-filled audio middle frame: {msg}")
            }
        }
    }
}

impl std::error::Error for MiddleFrameError {}

impl From<io::Error> for MiddleFrameError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

/// Verify audio frame/page integrity around the file's midpoint in bounded O(1) memory and I/O.
///
/// Supports FLAC (`0xFFF8..0xFFF9` sync + RFC 9639 CRC-8), MP3 (consecutive MPEG Layer III
/// frame sync + bitrate/sample-rate validation), and Ogg/Opus (`OggS` capture pattern +
/// RFC 3533 Ogg CRC-32 checksum). Rejects symlinks, zero-filled interiors, corrupt headers,
/// and corrupted middle frames/pages fail-closed.
pub fn verify_audio_middle_frame(path: &Path) -> Result<MiddleFrameProof, MiddleFrameError> {
    let Some(mut file) = crate::regular_file_nofollow(path)? else {
        return Err(MiddleFrameError::UnsupportedFormat(
            "symlinks and non-regular files are rejected",
        ));
    };
    let len = file.metadata()?.len();
    if len < 16 {
        return Err(MiddleFrameError::CorruptHeader(
            "audio file is shorter than minimum header size",
        ));
    }

    let prefix_len =
        usize::try_from(len.min(PREFIX_SCAN_BYTES as u64)).unwrap_or(PREFIX_SCAN_BYTES);
    let mut prefix = vec![0u8; prefix_len];
    file.read_exact(&mut prefix)?;

    let proof = if prefix.starts_with(b"fLaC") {
        verify_flac_middle(&mut file, len, &prefix)?
    } else if prefix.starts_with(b"OggS\0") {
        verify_ogg_opus_middle(&mut file, len, &prefix)?
    } else if prefix.starts_with(b"ID3") || (prefix[0] == 0xff && (prefix[1] & 0xe6) == 0xe2) {
        verify_mp3_middle(&mut file, len, &prefix)?
    } else {
        return Err(MiddleFrameError::UnsupportedFormat(
            "unrecognized audio container magic",
        ));
    };

    if file.metadata()?.len() != len {
        return Err(MiddleFrameError::CorruptOrZeroFilledMiddle(
            "file length changed during middle-frame inspection",
        ));
    }

    Ok(proof)
}

fn read_midpoint_window(
    file: &mut File,
    audio_start: u64,
    len: u64,
    window_bytes: usize,
) -> Result<(u64, Vec<u8>), MiddleFrameError> {
    if len <= audio_start {
        return Err(MiddleFrameError::CorruptHeader(
            "audio payload is empty after container header",
        ));
    }
    let payload_len = len - audio_start;
    let mid = audio_start + payload_len / 2;
    let half = (window_bytes / 2) as u64;
    let start = mid.saturating_sub(half).max(audio_start);
    let end = start.saturating_add(window_bytes as u64).min(len);
    let to_read = usize::try_from(end - start)
        .map_err(|_| MiddleFrameError::CorruptOrZeroFilledMiddle("window overflow"))?;
    if to_read == 0 {
        return Err(MiddleFrameError::CorruptOrZeroFilledMiddle(
            "empty midpoint inspection window",
        ));
    }
    file.seek(SeekFrom::Start(start))?;
    let mut buf = vec![0u8; to_read];
    file.read_exact(&mut buf)?;
    Ok((start, buf))
}

fn has_zero_filled_midpoint(buf: &[u8], window_start: u64, mid: u64) -> bool {
    if buf.is_empty() {
        return true;
    }
    let rel_mid = usize::try_from(mid.saturating_sub(window_start))
        .unwrap_or(buf.len() / 2)
        .min(buf.len() - 1);
    if buf[rel_mid] == 0 {
        let mut left = rel_mid;
        while left > 0 && buf[left - 1] == 0 {
            left -= 1;
        }
        let mut right = rel_mid + 1;
        while right < buf.len() && buf[right] == 0 {
            right += 1;
        }
        let run = right - left;
        if run >= MIN_ZERO_FILL_REJECT_RUN || (buf.len() >= 1024 && run * 2 >= buf.len()) {
            return true;
        }
    }
    // Also detect large zero-filled holes beginning or ending near `rel_mid` (e.g. at `mid + 1`).
    let scan_lo = rel_mid.saturating_sub(ZERO_FILL_SCAN_RADIUS);
    let scan_hi = rel_mid.saturating_add(ZERO_FILL_SCAN_RADIUS).min(buf.len());
    let mut cur_run = 0usize;
    for &b in &buf[scan_lo..scan_hi] {
        if b == 0 {
            cur_run += 1;
            if cur_run >= MIN_ZERO_FILL_REJECT_RUN {
                return true;
            }
        } else {
            cur_run = 0;
        }
    }
    false
}

// ---- FLAC middle-frame verification ----

fn flac_u24(bytes: &[u8]) -> u64 {
    u64::from(u32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]]))
}

fn flac_crc8(bytes: &[u8]) -> bool {
    let mut crc = 0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc <<= 1;
            if crc & 0x100 != 0 {
                crc ^= 0x07;
            }
        }
    }
    (crc & 0xff) == 0
}

fn flac_coded_number(bytes: &[u8], variable_blocksize: bool) -> Option<(u64, usize)> {
    let first = *bytes.first()?;
    let n = first.leading_ones() as usize;
    if n == 0 {
        return Some((u64::from(first), 1));
    }
    let max_n = if variable_blocksize { 7 } else { 6 };
    if !(2..=max_n).contains(&n) {
        return None;
    }
    let mut value = u64::from(first & (0x7f >> n));
    for &byte in bytes.get(1..n)? {
        if (byte & 0xc0) != 0x80 {
            return None;
        }
        value = (value << 6) | u64::from(byte & 0x3f);
    }
    let min_bits = [7, 11, 16, 21, 26, 31][n - 2];
    (value >= (1u64 << min_bits)).then_some((value, n))
}

struct FlacStreamParams {
    audio_start: u64,
    rate: u64,
    channels: u8,
    bits: u8,
    min_frame: u64,
}

fn parse_flac_stream_params(
    file: &mut File,
    len: u64,
    prefix: &[u8],
) -> Result<FlacStreamParams, MiddleFrameError> {
    if prefix.len() < 42 || !prefix.starts_with(b"fLaC") {
        return Err(MiddleFrameError::CorruptHeader("truncated FLAC STREAMINFO"));
    }
    if (prefix[4] & 0x7f) != 0 || flac_u24(&prefix[5..8]) != 34 {
        return Err(MiddleFrameError::CorruptHeader(
            "invalid FLAC STREAMINFO block header",
        ));
    }
    let info = &prefix[8..42];
    let min_frame = flac_u24(&info[4..7]);
    let packed = u64::from_be_bytes(
        info[10..18]
            .try_into()
            .map_err(|_| MiddleFrameError::CorruptHeader("invalid STREAMINFO fields"))?,
    );
    let rate = packed >> 44;
    let channels = ((packed >> 41) & 7) as u8 + 1;
    let bits = ((packed >> 36) & 31) as u8 + 1;
    if !(1..=655_350).contains(&rate) || !(4..=32).contains(&bits) {
        return Err(MiddleFrameError::CorruptHeader(
            "out-of-range FLAC sample rate or bit depth",
        ));
    }

    let mut pos: u64 = 42;
    let mut last = (prefix[4] & 0x80) != 0;
    let mut blocks = 0usize;
    while !last {
        blocks += 1;
        if blocks > 128 || pos.saturating_add(4) > len {
            return Err(MiddleFrameError::CorruptHeader(
                "unterminated FLAC metadata block chain",
            ));
        }
        let header = if (pos as usize) + 4 <= prefix.len() {
            let p = pos as usize;
            [prefix[p], prefix[p + 1], prefix[p + 2], prefix[p + 3]]
        } else {
            file.seek(SeekFrom::Start(pos))?;
            let mut h = [0u8; 4];
            file.read_exact(&mut h)?;
            h
        };
        if (header[0] & 0x7f) == 127 {
            return Err(MiddleFrameError::CorruptHeader(
                "invalid FLAC metadata block type 127",
            ));
        }
        last = (header[0] & 0x80) != 0;
        let block_len = flac_u24(&header[1..4]);
        pos = pos.checked_add(4 + block_len).filter(|&p| p < len).ok_or(
            MiddleFrameError::CorruptHeader("FLAC metadata block extends past EOF"),
        )?;
    }

    Ok(FlacStreamParams {
        audio_start: pos,
        rate,
        channels,
        bits,
        min_frame: min_frame.max(10),
    })
}

pub(crate) fn validate_flac_frame_header_at(
    data: &[u8],
    expected_rate: u64,
    expected_channels: u8,
    expected_bits: u8,
) -> Option<usize> {
    if data.len() < 6 {
        return None;
    }
    if data[0] != 0xff || (data[1] & 0xfe) != 0xf8 {
        return None;
    }
    if (data[3] & 1) != 0 {
        return None;
    }
    let variable_blocksize = (data[1] & 1) != 0;
    let (_frame_or_sample, num_len) = flac_coded_number(data.get(4..)?, variable_blocksize)?;
    let mut p = 4 + num_len;

    let channels = match data[3] >> 4 {
        v @ 0..=7 => v + 1,
        8..=10 => 2,
        _ => return None,
    };
    if channels != expected_channels {
        return None;
    }

    let bits = match (data[3] >> 1) & 7 {
        0 => expected_bits,
        1 => 8,
        2 => 12,
        4 => 16,
        5 => 20,
        6 => 24,
        7 => 32,
        _ => return None,
    };
    if bits != expected_bits {
        return None;
    }

    let block_code = data[2] >> 4;
    match block_code {
        0 => return None,
        1..=5 | 8..=15 => {}
        6 => {
            data.get(p)?;
            p += 1;
        }
        7 => {
            data.get(p..p + 2)?;
            p += 2;
        }
        _ => return None,
    }

    let rate_code = data[2] & 0x0f;
    let rate = match rate_code {
        0 => expected_rate,
        v @ 1..=11 => [
            88_200, 176_400, 192_000, 8_000, 16_000, 22_050, 24_000, 32_000, 44_100, 48_000, 96_000,
        ][usize::from(v - 1)],
        12 => {
            let v = u64::from(*data.get(p)?);
            p += 1;
            v * 1000
        }
        13 => {
            let b = data.get(p..p + 2)?;
            p += 2;
            u64::from(u16::from_be_bytes([b[0], b[1]]))
        }
        14 => {
            let b = data.get(p..p + 2)?;
            p += 2;
            u64::from(u16::from_be_bytes([b[0], b[1]])) * 10
        }
        _ => return None,
    };
    if rate != expected_rate {
        return None;
    }

    let header_with_crc = data.get(..=p)?;
    if !flac_crc8(header_with_crc) {
        return None;
    }
    Some(p + 1)
}

fn verify_flac_middle(
    file: &mut File,
    len: u64,
    prefix: &[u8],
) -> Result<MiddleFrameProof, MiddleFrameError> {
    let params = parse_flac_stream_params(file, len, prefix)?;
    let mid = params.audio_start + (len - params.audio_start) / 2;
    let (win_start, buf) =
        read_midpoint_window(file, params.audio_start, len, MIDPOINT_WINDOW_BYTES)?;

    if has_zero_filled_midpoint(&buf, win_start, mid) {
        return Err(MiddleFrameError::CorruptOrZeroFilledMiddle(
            "zero-filled interior detected around FLAC midpoint",
        ));
    }

    let rel_mid = usize::try_from(mid.saturating_sub(win_start))
        .unwrap_or(buf.len() / 2)
        .min(buf.len().saturating_sub(1));

    if buf.len() < 6 {
        return Err(MiddleFrameError::CorruptOrZeroFilledMiddle(
            "FLAC midpoint window shorter than minimum frame header",
        ));
    }

    // Scan outward from the exact midpoint for a valid CRC-8 verified FLAC frame header.
    let mut found_offsets: Vec<usize> = Vec::new();
    for (i, w) in buf.windows(6).enumerate() {
        if w[0] == 0xff
            && (w[1] & 0xfe) == 0xf8
            && validate_flac_frame_header_at(&buf[i..], params.rate, params.channels, params.bits)
                .is_some()
        {
            // Ensure distinct frame spacing >= min_frame when counting multiple frames.
            if found_offsets
                .last()
                .is_none_or(|&prev| (i - prev) as u64 >= params.min_frame)
            {
                found_offsets.push(i);
            }
        }
    }

    let Some(&best_rel) = found_offsets
        .iter()
        .min_by_key(|&&pos| pos.abs_diff(rel_mid))
    else {
        return Err(MiddleFrameError::CorruptOrZeroFilledMiddle(
            "no valid CRC-8 FLAC frame header found around midpoint",
        ));
    };

    // For multi-frame files larger than a small single-frame fixture, require a frame within the
    // interior rather than only at `audio_start`, and bound distance from midpoint.
    let verified_offset = win_start + best_rel as u64;
    if len - params.audio_start >= 8192
        && verified_offset == params.audio_start
        && found_offsets.len() < 2
    {
        return Err(MiddleFrameError::CorruptOrZeroFilledMiddle(
            "only initial FLAC frame found; interior frames missing or corrupted",
        ));
    }
    if buf.len() >= 96 * 1024 && best_rel.abs_diff(rel_mid) > 48 * 1024 {
        return Err(MiddleFrameError::CorruptOrZeroFilledMiddle(
            "no valid CRC-8 FLAC frame header found near midpoint",
        ));
    }

    Ok(MiddleFrameProof {
        codec: MiddleFrameCodec::Flac,
        file_len: len,
        audio_start_offset: params.audio_start,
        verified_offset,
        consecutive_frames_verified: found_offsets.len().min(8),
    })
}

// ---- MP3 middle-frame verification ----

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Mp3FrameHeader {
    version_bits: u8,
    rate: u64,
    channels: u8,
    length: usize,
}

fn parse_mp3_frame_header(header: &[u8]) -> Option<Mp3FrameHeader> {
    if header.len() < 4 {
        return None;
    }
    let [a, b, c, d] = [header[0], header[1], header[2], header[3]];
    // 11-bit frame sync + Layer III (`01` in bits 1..2).
    if a != 0xff || (b & 0xe6) != 0xe2 {
        return None;
    }
    let version_bits = (b >> 3) & 0x03;
    let divisor = match version_bits {
        3 => 1u64, // MPEG 1
        2 => 2u64, // MPEG 2
        0 => 4u64, // MPEG 2.5
        _ => return None,
    };
    let rate_idx = usize::from((c >> 2) & 0x03);
    let base_rate = [44_100u64, 48_000, 32_000].get(rate_idx)?;
    let rate = base_rate / divisor;
    let br_idx = usize::from(c >> 4).checked_sub(1)?;
    let kbps = if divisor == 1 {
        [
            32u64, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
        ]
    } else {
        [8u64, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160]
    };
    let bitrate = kbps.get(br_idx)? * 1000;
    let samples = if divisor == 1 { 1152u64 } else { 576u64 };
    let padding = u64::from((c >> 1) & 1);
    let length = usize::try_from(samples * bitrate / (8 * rate) + padding).ok()?;
    if !(24..=1441).contains(&length) {
        return None;
    }
    if (d & 0x03) == 2 {
        return None; // reserved emphasis
    }
    let channels = if (d >> 6) == 3 { 1 } else { 2 };
    Some(Mp3FrameHeader {
        version_bits,
        rate,
        channels,
        length,
    })
}

fn id3v2_end_offset(prefix: &[u8], len: u64) -> Result<u64, MiddleFrameError> {
    if !prefix.starts_with(b"ID3") {
        return Ok(0);
    }
    if prefix.len() < 10 {
        return Err(MiddleFrameError::CorruptHeader("truncated ID3v2 header"));
    }
    let mut size: u64 = 0;
    for &b in &prefix[6..10] {
        if b >= 128 {
            return Err(MiddleFrameError::CorruptHeader(
                "invalid syncsafe ID3v2 size",
            ));
        }
        size = (size << 7) | u64::from(b);
    }
    let footer = if (prefix[5] & 0x10) != 0 { 10 } else { 0 };
    let end = 10u64
        .checked_add(size)
        .and_then(|v| v.checked_add(footer))
        .filter(|&v| v < len)
        .ok_or(MiddleFrameError::CorruptHeader(
            "ID3v2 tag extends past EOF",
        ))?;
    Ok(end)
}

fn verify_mp3_middle(
    file: &mut File,
    len: u64,
    prefix: &[u8],
) -> Result<MiddleFrameProof, MiddleFrameError> {
    let audio_start = id3v2_end_offset(prefix, len)?;
    let mid = audio_start + (len - audio_start) / 2;
    let (win_start, buf) = read_midpoint_window(file, audio_start, len, MIDPOINT_WINDOW_BYTES)?;

    if has_zero_filled_midpoint(&buf, win_start, mid) {
        return Err(MiddleFrameError::CorruptOrZeroFilledMiddle(
            "zero-filled interior detected around MP3 midpoint",
        ));
    }

    let rel_mid = usize::try_from(mid.saturating_sub(win_start))
        .unwrap_or(buf.len() / 2)
        .min(buf.len().saturating_sub(1));

    // Search near midpoint (within +/- 8 KiB) for a valid chain of >= 2 consecutive MPEG Layer III frames.
    let search_lo = rel_mid.saturating_sub(8192);
    let search_hi = (rel_mid + 8192).min(buf.len().saturating_sub(4));

    let mut best: Option<(usize, usize)> = None;
    for start in search_lo..=search_hi {
        let Some(first) = parse_mp3_frame_header(&buf[start..]) else {
            continue;
        };
        let mut cursor = start + first.length;
        let mut count = 1usize;
        while count < 4 && cursor + 4 <= buf.len() {
            let Some(next) = parse_mp3_frame_header(&buf[cursor..]) else {
                break;
            };
            if next.version_bits != first.version_bits
                || next.rate != first.rate
                || next.channels != first.channels
            {
                break;
            }
            count += 1;
            cursor += next.length;
        }
        if count >= 2 {
            // Confirm midpoint falls inside or adjacent to this verified consecutive chain.
            if best.is_none_or(|(prev_pos, prev_cnt)| {
                count > prev_cnt
                    || (count == prev_cnt && start.abs_diff(rel_mid) < prev_pos.abs_diff(rel_mid))
            }) {
                best = Some((start, count));
            }
        }
    }

    let Some((offset_rel, count)) = best else {
        return Err(MiddleFrameError::CorruptOrZeroFilledMiddle(
            "no consecutive valid MP3 frames found around midpoint",
        ));
    };

    // Ensure the exact midpoint byte itself is not sitting in a corrupted gap between valid frames:
    // verify there is a valid frame whose span covers or starts within one max frame (1441B) of rel_mid.
    if offset_rel.abs_diff(rel_mid) > 1441 * 2 {
        return Err(MiddleFrameError::CorruptOrZeroFilledMiddle(
            "MP3 midpoint lies inside a corrupted gap",
        ));
    }

    Ok(MiddleFrameProof {
        codec: MiddleFrameCodec::Mp3,
        file_len: len,
        audio_start_offset: audio_start,
        verified_offset: win_start + offset_rel as u64,
        consecutive_frames_verified: count,
    })
}

// ---- Ogg/Opus middle-frame verification ----

fn validate_ogg_page_at(data: &[u8], expected_serial: [u8; 4]) -> Option<usize> {
    if data.len() < 27 || &data[..5] != b"OggS\0" {
        return None;
    }
    if data[14..18] != expected_serial {
        return None;
    }
    let seg_count = usize::from(data[26]);
    let header_len = 27usize.checked_add(seg_count)?;
    if data.len() < header_len {
        return None;
    }
    let payload_len: usize = data[27..header_len].iter().map(|&n| usize::from(n)).sum();
    let total_len = header_len.checked_add(payload_len)?;
    if total_len > MAX_OGG_PAGE_BYTES || data.len() < total_len {
        return None;
    }
    let expected_crc = u32::from_le_bytes([data[22], data[23], data[24], data[25]]);
    if crate::ogg::crc_page(&data[..total_len]) != expected_crc {
        return None;
    }
    Some(total_len)
}

fn verify_ogg_opus_middle(
    file: &mut File,
    len: u64,
    prefix: &[u8],
) -> Result<MiddleFrameProof, MiddleFrameError> {
    if prefix.len() < 36 || &prefix[..5] != b"OggS\0" {
        return Err(MiddleFrameError::CorruptHeader("truncated Ogg header"));
    }
    let serial: [u8; 4] = [prefix[14], prefix[15], prefix[16], prefix[17]];
    let first_page_len = validate_ogg_page_at(prefix, serial).ok_or(
        MiddleFrameError::CorruptHeader("invalid initial Ogg page or CRC"),
    )?;
    let first_seg_count = usize::from(prefix[26]);
    let first_body = &prefix[27 + first_seg_count..first_page_len];
    if !first_body.starts_with(b"OpusHead\x01") {
        return Err(MiddleFrameError::UnsupportedFormat(
            "Ogg stream is not Opus (missing OpusHead)",
        ));
    }

    // Advance past OpusTags page if present in prefix so audio_start reflects audio pages.
    let audio_start = if first_page_len < prefix.len() {
        validate_ogg_page_at(&prefix[first_page_len..], serial)
            .map(|second_len| (first_page_len + second_len) as u64)
            .unwrap_or(first_page_len as u64)
    } else {
        first_page_len as u64
    };

    let mid = audio_start + (len.saturating_sub(audio_start)) / 2;
    let (win_start, buf) = read_midpoint_window(file, audio_start, len, MIDPOINT_WINDOW_BYTES)?;

    if has_zero_filled_midpoint(&buf, win_start, mid) {
        return Err(MiddleFrameError::CorruptOrZeroFilledMiddle(
            "zero-filled interior detected around Ogg/Opus midpoint",
        ));
    }

    let rel_mid = usize::try_from(mid.saturating_sub(win_start))
        .unwrap_or(buf.len() / 2)
        .min(buf.len().saturating_sub(1));

    // Locate `OggS\0` capture patterns around the midpoint; if a page directly covers `rel_mid`
    // and fails CRC-32, fail closed immediately! Bound total CRC work and corrupt captures so
    // crafted overlapping headers cannot trigger quadratic CPU amplification.
    let mut best_valid: Option<(usize, usize)> = None;
    let mut corrupt_captures = 0usize;
    let mut total_crc_bytes = 0usize;
    let mut i = 0usize;
    while i + 27 <= buf.len() {
        if &buf[i..i + 5] == b"OggS\0" && buf[i + 14..i + 18] == serial {
            let seg_count = usize::from(buf[i + 26]);
            if let Some(header_end) = i.checked_add(27).and_then(|v| v.checked_add(seg_count)) {
                if header_end <= buf.len() {
                    let payload_len: usize = buf[i + 27..header_end]
                        .iter()
                        .map(|&n| usize::from(n))
                        .sum();
                    if let Some(page_end) = header_end.checked_add(payload_len) {
                        let page_len = page_end - i;
                        if page_end <= buf.len() && page_len <= MAX_OGG_PAGE_BYTES {
                            total_crc_bytes = total_crc_bytes.saturating_add(page_len);
                            if total_crc_bytes > MAX_OGG_CRC_BYTES {
                                return Err(MiddleFrameError::CorruptOrZeroFilledMiddle(
                                    "Ogg/Opus midpoint CRC verification budget exceeded",
                                ));
                            }
                            if let Some(valid_len) = validate_ogg_page_at(&buf[i..], serial) {
                                if best_valid.is_none_or(|(prev_pos, _)| {
                                    i.abs_diff(rel_mid) < prev_pos.abs_diff(rel_mid)
                                }) {
                                    best_valid = Some((i, valid_len));
                                }
                                i += valid_len;
                                continue;
                            } else if i <= rel_mid && rel_mid < page_end {
                                return Err(MiddleFrameError::CorruptOrZeroFilledMiddle(
                                    "Ogg/Opus page covering midpoint failed CRC-32 checksum",
                                ));
                            } else {
                                corrupt_captures += 1;
                                if corrupt_captures >= MAX_OGG_CORRUPT_CAPTURES {
                                    return Err(MiddleFrameError::CorruptOrZeroFilledMiddle(
                                        "excessive corrupt Ogg/Opus page captures in midpoint window",
                                    ));
                                }
                            }
                        }
                    }
                }
            }
        }
        i += 1;
    }

    let saw_corrupt_capture = corrupt_captures > 0;

    if saw_corrupt_capture && best_valid.is_none() {
        return Err(MiddleFrameError::CorruptOrZeroFilledMiddle(
            "Ogg/Opus midpoint pages failed CRC-32 checksum",
        ));
    }

    let Some((offset_rel, page_len)) = best_valid else {
        return Err(MiddleFrameError::CorruptOrZeroFilledMiddle(
            "no valid CRC-32 verified Ogg/Opus page found around midpoint",
        ));
    };

    // If the verified page does not cover rel_mid and another OggS capture was corrupt, reject.
    if saw_corrupt_capture && !(offset_rel <= rel_mid && rel_mid < offset_rel + page_len) {
        return Err(MiddleFrameError::CorruptOrZeroFilledMiddle(
            "corrupted Ogg/Opus page detected in midpoint window",
        ));
    }

    Ok(MiddleFrameProof {
        codec: MiddleFrameCodec::OggOpus,
        file_len: len,
        audio_start_offset: audio_start,
        verified_offset: win_start + offset_rel as u64,
        consecutive_frames_verified: 1,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn crc8_calc(bytes: &[u8]) -> u8 {
        let mut crc = 0u32;
        for &byte in bytes {
            crc ^= u32::from(byte);
            for _ in 0..8 {
                crc <<= 1;
                if crc & 0x100 != 0 {
                    crc ^= 0x07;
                }
            }
        }
        (crc & 0xff) as u8
    }

    fn crc16_calc(bytes: &[u8]) -> u16 {
        let mut crc = 0u32;
        for &byte in bytes {
            crc ^= u32::from(byte) << 8;
            for _ in 0..8 {
                crc <<= 1;
                if crc & 0x10000 != 0 {
                    crc ^= 0x8005;
                }
            }
        }
        (crc & 0xffff) as u16
    }

    fn encode_flac_utf8_num(val: u64) -> Vec<u8> {
        if val < 0x80 {
            vec![val as u8]
        } else if val < 0x800 {
            vec![0xc0 | ((val >> 6) as u8), 0x80 | ((val & 0x3f) as u8)]
        } else {
            vec![
                0xe0 | ((val >> 12) as u8),
                0x80 | (((val >> 6) & 0x3f) as u8),
                0x80 | ((val & 0x3f) as u8),
            ]
        }
    }

    fn build_multiframe_flac(frame_count: u64) -> (Vec<u8>, usize, usize) {
        let block_size: u16 = 576; // code 0x2 => 576 samples
        let sample_rate: u64 = 44_100; // code 0x9 => 44.1 kHz
        let total_samples = frame_count * u64::from(block_size);

        let mut frames_bytes = Vec::new();
        let mut min_frame: u32 = u32::MAX;
        let mut max_frame: u32 = 0;

        for idx in 0..frame_count {
            let mut frame = Vec::new();
            // Fixed blocksize sync 0xFFF8, block_code=2 (576), rate_code=9 (44100),
            // channels=0 (1 ch mono), bits=4 (16-bit), reserved=0.
            frame.extend_from_slice(&[0xff, 0xf8, 0x29, 0x08]);
            frame.extend_from_slice(&encode_flac_utf8_num(idx));
            let hdr_crc = crc8_calc(&frame);
            frame.push(hdr_crc);
            // Constant silence subframe payload (200 bytes deterministic non-zero pattern).
            frame.extend_from_slice(&[0x02, 0x00, 0x00]);
            for j in 0..197u8 {
                frame.push(0x21u8.wrapping_add(j).wrapping_add((idx & 0x3f) as u8));
            }
            let fcrc = crc16_calc(&frame);
            frame.extend_from_slice(&fcrc.to_be_bytes());

            let flen = frame.len() as u32;
            min_frame = min_frame.min(flen);
            max_frame = max_frame.max(flen);
            frames_bytes.extend_from_slice(&frame);
        }

        // Build fLaC + last STREAMINFO (34 bytes).
        let mut out = Vec::new();
        out.extend_from_slice(b"fLaC");
        out.extend_from_slice(&[0x80, 0x00, 0x00, 34]);
        out.extend_from_slice(&block_size.to_be_bytes());
        out.extend_from_slice(&block_size.to_be_bytes());
        out.extend_from_slice(&min_frame.to_be_bytes()[1..4]);
        out.extend_from_slice(&max_frame.to_be_bytes()[1..4]);
        // channels - 1 = 0 (mono), bits_per_sample - 1 = 15 (16-bit)
        let packed: u64 = (sample_rate << 44) | (15 << 36) | total_samples;
        out.extend_from_slice(&packed.to_be_bytes());
        out.extend_from_slice(&[0u8; 16]); // MD5 placeholder
        let audio_start = out.len();
        out.extend_from_slice(&frames_bytes);
        (out, audio_start, max_frame as usize)
    }

    fn build_mp3_fixture(frame_count: usize) -> Vec<u8> {
        let mut out = b"ID3\x04\x00\x00\x00\x00\x00\x0cTIT2\x00\x00\x00\x02\x00\x00\x03A".to_vec();
        // 128 kbit/s, 48 kHz MPEG1 Layer III frame = 384 bytes.
        let mut packet = [0x55u8; 384];
        packet[..4].copy_from_slice(&[0xff, 0xfb, 0x94, 0x00]);
        for _ in 0..frame_count {
            out.extend_from_slice(&packet);
        }
        out
    }

    fn build_ogg_page(flags: u8, seq: u32, granule: u64, packet: &[u8]) -> Vec<u8> {
        let mut data = b"OggS\0".to_vec();
        data.push(flags);
        data.extend_from_slice(&granule.to_le_bytes());
        data.extend_from_slice(&0x1234_5678u32.to_le_bytes());
        data.extend_from_slice(&seq.to_le_bytes());
        data.extend_from_slice(&[0u8; 4]);
        let mut segs = Vec::new();
        let mut rem = packet.len();
        while rem >= 255 {
            segs.push(255u8);
            rem -= 255;
        }
        segs.push(rem as u8);
        data.push(segs.len() as u8);
        data.extend_from_slice(&segs);
        data.extend_from_slice(packet);
        let sum = crate::ogg::crc(&data);
        data[22..26].copy_from_slice(&sum.to_le_bytes());
        data
    }

    fn build_ogg_opus_fixture(audio_pages: u32) -> (Vec<u8>, Vec<(usize, usize)>) {
        let mut out = Vec::new();
        out.extend_from_slice(&build_ogg_page(
            2,
            0,
            0,
            b"OpusHead\x01\x01\x38\x01\x80\xbb\0\0\0\0\0",
        ));
        let tags = b"OpusTags\0\0\0\0\0\0\0\0";
        out.extend_from_slice(&build_ogg_page(0, 1, 0, tags));
        let mut spans = Vec::new();
        let silence = vec![0xf8, 0xff, 0xfe];
        for i in 0..audio_pages {
            let start = out.len();
            let flags = if i + 1 == audio_pages { 4 } else { 0 };
            let granule = u64::from(i + 1) * 960;
            let page = build_ogg_page(flags, i + 2, granule, &silence);
            out.extend_from_slice(&page);
            spans.push((start, out.len()));
        }
        (out, spans)
    }

    #[test]
    fn middle_frame_flac_accepts_valid_multiframe_and_rejects_zeroed_or_corrupt_middle() {
        let dir = tempfile::tempdir().unwrap();
        let (valid, audio_start, frame_len) = build_multiframe_flac(800);
        assert!(valid.len() > 150_000);
        let valid_path = dir.path().join("valid.flac");
        std::fs::write(&valid_path, &valid).unwrap();

        let proof = verify_audio_middle_frame(&valid_path).unwrap();
        assert_eq!(proof.codec, MiddleFrameCodec::Flac);
        assert_eq!(proof.audio_start_offset, audio_start as u64);
        assert!(proof.verified_offset > audio_start as u64);
        assert!(crate::probe(&valid_path).unwrap().is_some());

        // Zero-fill a large interior region around midpoint (header and final frame remain intact!).
        let mut zeroed = valid.clone();
        let mid = audio_start + (valid.len() - audio_start) / 2;
        zeroed[mid - 32_768..mid + 32_768].fill(0);
        let zeroed_path = dir.path().join("zeroed.flac");
        std::fs::write(&zeroed_path, &zeroed).unwrap();
        assert!(matches!(
            verify_audio_middle_frame(&zeroed_path),
            Err(MiddleFrameError::CorruptOrZeroFilledMiddle(_))
        ));
        assert!(crate::probe(&zeroed_path).unwrap().is_none());

        // Corrupt all frame sync/CRC bytes across the midpoint window (keeping header + tail intact).
        let mut corrupt = valid.clone();
        let lo = mid.saturating_sub(65_536).max(audio_start + frame_len);
        let hi = (mid + 65_536).min(valid.len() - frame_len * 2);
        for b in &mut corrupt[lo..hi] {
            *b ^= 0x5a;
        }
        let corrupt_path = dir.path().join("corrupt.flac");
        std::fs::write(&corrupt_path, &corrupt).unwrap();
        assert!(matches!(
            verify_audio_middle_frame(&corrupt_path),
            Err(MiddleFrameError::CorruptOrZeroFilledMiddle(_))
        ));
    }

    #[test]
    fn middle_frame_mp3_accepts_valid_stream_and_rejects_zeroed_or_corrupt_middle() {
        let dir = tempfile::tempdir().unwrap();
        let valid = build_mp3_fixture(500); // ~192 KiB
        let valid_path = dir.path().join("valid.mp3");
        std::fs::write(&valid_path, &valid).unwrap();

        let proof = verify_audio_middle_frame(&valid_path).unwrap();
        assert_eq!(proof.codec, MiddleFrameCodec::Mp3);
        assert!(proof.consecutive_frames_verified >= 2);

        // Zero-fill middle 32 KiB (header + tail remain intact).
        let mut zeroed = valid.clone();
        let mid = valid.len() / 2;
        zeroed[mid - 16_384..mid + 16_384].fill(0);
        let zeroed_path = dir.path().join("zeroed.mp3");
        std::fs::write(&zeroed_path, &zeroed).unwrap();
        assert!(matches!(
            verify_audio_middle_frame(&zeroed_path),
            Err(MiddleFrameError::CorruptOrZeroFilledMiddle(_))
        ));

        // Corrupt middle 20 KiB with non-zero garbage (no consecutive valid MP3 frames).
        let mut corrupt = valid.clone();
        corrupt[mid - 10_240..mid + 10_240].fill(0x33);
        let corrupt_path = dir.path().join("corrupt.mp3");
        std::fs::write(&corrupt_path, &corrupt).unwrap();
        assert!(matches!(
            verify_audio_middle_frame(&corrupt_path),
            Err(MiddleFrameError::CorruptOrZeroFilledMiddle(_))
        ));
    }

    #[test]
    fn middle_frame_ogg_opus_accepts_valid_stream_and_rejects_zeroed_or_bad_crc_middle() {
        let dir = tempfile::tempdir().unwrap();
        let (valid, spans) = build_ogg_opus_fixture(400);
        let valid_path = dir.path().join("valid.opus");
        std::fs::write(&valid_path, &valid).unwrap();

        let proof = verify_audio_middle_frame(&valid_path).unwrap();
        assert_eq!(proof.codec, MiddleFrameCodec::OggOpus);
        assert!(proof.verified_offset >= proof.audio_start_offset);

        // Flip 1 bit inside the exact Ogg page covering the midpoint -> CRC-32 mismatch fails closed.
        let mut bad_crc = valid.clone();
        let mid_span = spans[spans.len() / 2];
        bad_crc[mid_span.1 - 1] ^= 0x01;
        let bad_crc_path = dir.path().join("bad_crc.opus");
        std::fs::write(&bad_crc_path, &bad_crc).unwrap();
        assert!(matches!(
            verify_audio_middle_frame(&bad_crc_path),
            Err(MiddleFrameError::CorruptOrZeroFilledMiddle(_))
        ));

        // Zero-fill a large interior slice across the midpoint.
        let mut zeroed = valid.clone();
        let mid = valid.len() / 2;
        let half = (valid.len() / 4).max(2048);
        zeroed[mid - half..mid + half].fill(0);
        let zeroed_path = dir.path().join("zeroed.opus");
        std::fs::write(&zeroed_path, &zeroed).unwrap();
        assert!(matches!(
            verify_audio_middle_frame(&zeroed_path),
            Err(MiddleFrameError::CorruptOrZeroFilledMiddle(_))
        ));
    }

    #[test]
    fn middle_frame_rejects_truncated_and_non_audio_inputs() {
        let dir = tempfile::tempdir().unwrap();
        let tiny = dir.path().join("tiny.flac");
        std::fs::write(&tiny, b"fLaC").unwrap();
        assert!(matches!(
            verify_audio_middle_frame(&tiny),
            Err(MiddleFrameError::CorruptHeader(_))
        ));

        let unknown = dir.path().join("text.bin");
        std::fs::write(&unknown, b"not an audio file at all 0123456789").unwrap();
        assert!(matches!(
            verify_audio_middle_frame(&unknown),
            Err(MiddleFrameError::UnsupportedFormat(_))
        ));

        // MP-P2-04: AAC ADTS (0xFF 0xF1) must return UnsupportedFormat, not MP3 CorruptOrZeroFilledMiddle.
        let adts = dir.path().join("sample.aac");
        std::fs::write(
            &adts,
            [
                0xff, 0xf1, 0x50, 0x80, 0x02, 0x1f, 0xfc, 0xde, 0x04, 0x00, 0x00, 0x00, 0x00, 0x00,
                0x00, 0x00,
            ],
        )
        .unwrap();
        assert!(matches!(
            verify_audio_middle_frame(&adts),
            Err(MiddleFrameError::UnsupportedFormat(_))
        ));
    }

    #[test]
    fn mp_p0_01_flac_43_byte_single_ff_returns_err_instead_of_panicking() {
        let dir = tempfile::tempdir().unwrap();
        let mut flac = Vec::new();
        flac.extend_from_slice(b"fLaC");
        flac.extend_from_slice(&[0x80, 0x00, 0x00, 34]); // last = 1, STREAMINFO len = 34
        flac.extend_from_slice(&16u16.to_be_bytes());
        flac.extend_from_slice(&16u16.to_be_bytes());
        flac.extend_from_slice(&[0, 0, 10]);
        flac.extend_from_slice(&[0, 0, 20]);
        let packed: u64 = (44_100u64 << 44) | (15 << 36) | 100;
        flac.extend_from_slice(&packed.to_be_bytes());
        flac.extend_from_slice(&[0u8; 16]);
        flac.push(0xff);
        assert_eq!(flac.len(), 43);

        let path = dir.path().join("min43.flac");
        std::fs::write(&path, &flac).unwrap();
        assert!(matches!(
            verify_audio_middle_frame(&path),
            Err(MiddleFrameError::CorruptOrZeroFilledMiddle(_))
        ));
    }

    #[test]
    fn mp_p1_03_ogg_opus_many_overlapping_bad_crc_captures_fails_closed_fast() {
        let dir = tempfile::tempdir().unwrap();
        let mut out = Vec::new();
        let serial = 0x1234_5678u32.to_le_bytes();
        out.extend_from_slice(&build_ogg_page(
            2,
            0,
            0,
            b"OpusHead\x01\x01\x38\x01\x80\xbb\0\0\0\0\0",
        ));
        out.extend_from_slice(&build_ogg_page(0, 1, 0, b"OpusTags\0\0\0\0\0\0\0\0"));
        let header_len = out.len();
        // Pack 2,000 overlapping bad-CRC OggS\0 captures with matching serial before midpoint.
        let mut body = vec![0x41u8; 132 * 1024 - header_len];
        for k in 0..2_000usize {
            let pos = k * 30;
            if pos + 28 >= body.len() {
                break;
            }
            body[pos..pos + 5].copy_from_slice(b"OggS\0");
            body[pos + 14..pos + 18].copy_from_slice(&serial);
            body[pos + 26] = 1;
            body[pos + 27] = 1;
        }
        out.extend_from_slice(&body);
        let path = dir.path().join("dos.opus");
        std::fs::write(&path, &out).unwrap();
        let start = std::time::Instant::now();
        assert!(matches!(
            verify_audio_middle_frame(&path),
            Err(MiddleFrameError::CorruptOrZeroFilledMiddle(_))
        ));
        assert!(
            start.elapsed() < std::time::Duration::from_secs(1),
            "Ogg bad-CRC DoS check took {:?}",
            start.elapsed()
        );
    }

    #[test]
    fn mp_p2_04_detects_zero_fill_hole_starting_after_midpoint() {
        let dir = tempfile::tempdir().unwrap();
        let (mut flac, audio_start, _) = build_multiframe_flac(800);
        let mid = audio_start + (flac.len() - audio_start) / 2;
        // Keep exact midpoint byte non-zero and zero-fill 6 KiB starting at mid + 1.
        flac[mid] = 0x55;
        flac[mid + 1..mid + 1 + 6144].fill(0);
        let path = dir.path().join("offset_zero.flac");
        std::fs::write(&path, &flac).unwrap();
        assert!(matches!(
            verify_audio_middle_frame(&path),
            Err(MiddleFrameError::CorruptOrZeroFilledMiddle(_))
        ));
    }
}
