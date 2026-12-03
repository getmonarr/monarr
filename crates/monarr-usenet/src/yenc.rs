use monarr_core::{MonarrError, Result};
use std::path::{Component, Path};

/// Maximum decoded yEnc segment size (8 MiB), matching the NNTP segment read cap.
pub const MAX_YENC_DECODED_BYTES: usize = 8 * 1024 * 1024;

/// Compile-time IEEE 802.3 CRC32 lookup table (reflected polynomial `0xEDB88320`).
const CRC32_TABLE: [u32; 256] = {
    let mut table = [0u32; 256];
    let mut i = 0usize;
    while i < 256 {
        let mut crc = i as u32;
        let mut j = 0;
        while j < 8 {
            if crc & 1 != 0 {
                crc = (crc >> 1) ^ 0xEDB8_8320;
            } else {
                crc >>= 1;
            }
            j += 1;
        }
        table[i] = crc;
        i += 1;
    }
    table
};

/// Compute the IEEE 802.3 CRC32 checksum of `data` in pure Rust without `unsafe`.
pub fn crc32(data: &[u8]) -> u32 {
    let mut crc = 0xFFFF_FFFFu32;
    for &b in data {
        let idx = ((crc ^ (b as u32)) & 0xFF) as usize;
        crc = (crc >> 8) ^ CRC32_TABLE[idx];
    }
    !crc
}

/// Perform RFC 3977 NNTP dot-unstuffing on a single line (leading `..` becomes `.`).
pub fn dot_unstuff_line(line: &[u8]) -> &[u8] {
    if line.starts_with(b"..") {
        &line[1..]
    } else {
        line
    }
}

/// Strictly sanitize a yEnc `name=` value into a safe single-component basename.
///
/// Rejects empty names, NUL bytes, directory separators (`/` and `\`), `.` and `..`
/// traversal components, and any non-normal path components.
pub fn sanitize_filename(raw: &str) -> Result<String> {
    let trimmed = raw.trim_matches(|c| c == '\r' || c == '\n').trim();
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed == "."
        || trimmed == ".."
        || trimmed.contains("..")
    {
        return Err(MonarrError::Parse(format!(
            "unsafe or invalid yEnc filename: {raw:?}"
        )));
    }

    let path = Path::new(trimmed);
    let mut comps = path.components();
    match (comps.next(), comps.next()) {
        (Some(Component::Normal(name)), None) => {
            let base = name
                .to_str()
                .ok_or_else(|| MonarrError::Parse("non-UTF-8 yEnc filename".into()))?;
            if base != trimmed {
                return Err(MonarrError::Parse(format!(
                    "yEnc filename must be a plain basename: {raw:?}"
                )));
            }
            Ok(base.to_string())
        }
        _ => Err(MonarrError::Parse(format!(
            "unsafe or invalid yEnc filename: {raw:?}"
        ))),
    }
}

/// Metadata and decoded payload for a single-part or multi-part yEnc v1.3 segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct YencSegment {
    pub name: String,
    pub file_size: u64,
    pub line_length: Option<u64>,
    pub part: Option<u32>,
    pub total_parts: Option<u32>,
    /// 1-based inclusive start offset from `=ypart begin=...`.
    pub begin: Option<u64>,
    /// 1-based inclusive end offset from `=ypart end=...`.
    pub end: Option<u64>,
    pub crc32: Option<u32>,
    pub pcrc32: Option<u32>,
    pub data: Vec<u8>,
}

impl YencSegment {
    /// Zero-based byte offset in the target output file where this segment belongs.
    pub fn write_offset(&self) -> u64 {
        self.begin.map(|b| b.saturating_sub(1)).unwrap_or(0)
    }
}

#[derive(Debug)]
struct YBeginHeader {
    line_length: Option<u64>,
    size: u64,
    part: Option<u32>,
    total: Option<u32>,
    name: String,
}

#[derive(Debug)]
struct YPartHeader {
    begin: u64,
    end: u64,
}

#[derive(Debug, Default)]
struct YEndFooter {
    size: Option<u64>,
    part: Option<u32>,
    pcrc32: Option<u32>,
    crc32: Option<u32>,
}

fn parse_ybegin(line: &[u8]) -> Result<YBeginHeader> {
    let rest = line
        .strip_prefix(b"=ybegin ")
        .ok_or_else(|| MonarrError::Parse("missing =ybegin prefix".into()))?;
    let text = std::str::from_utf8(rest)
        .map_err(|_| MonarrError::Parse("=ybegin header is not valid UTF-8".into()))?;

    let (params_str, raw_name) = if let Some(after) = text.strip_prefix("name=") {
        ("", after)
    } else if let Some(pos) = text.find(" name=") {
        (&text[..pos], &text[pos + " name=".len()..])
    } else {
        return Err(MonarrError::Parse("=ybegin header missing name=".into()));
    };

    let name = sanitize_filename(raw_name)?;
    let mut line_length = None;
    let mut size = None;
    let mut part = None;
    let mut total = None;

    for token in params_str.split_ascii_whitespace() {
        let Some((k, v)) = token.split_once('=') else {
            continue;
        };
        match k {
            "line" => {
                line_length = Some(
                    v.parse::<u64>()
                        .map_err(|_| MonarrError::Parse("invalid =ybegin line=".into()))?,
                );
            }
            "size" => {
                size = Some(
                    v.parse::<u64>()
                        .map_err(|_| MonarrError::Parse("invalid =ybegin size=".into()))?,
                );
            }
            "part" => {
                part = Some(
                    v.parse::<u32>()
                        .map_err(|_| MonarrError::Parse("invalid =ybegin part=".into()))?,
                );
            }
            "total" => {
                total = Some(
                    v.parse::<u32>()
                        .map_err(|_| MonarrError::Parse("invalid =ybegin total=".into()))?,
                );
            }
            _ => {}
        }
    }

    let size = size.ok_or_else(|| MonarrError::Parse("=ybegin header missing size=".into()))?;
    Ok(YBeginHeader {
        line_length,
        size,
        part,
        total,
        name,
    })
}

fn parse_ypart(line: &[u8]) -> Result<YPartHeader> {
    let rest = line
        .strip_prefix(b"=ypart ")
        .ok_or_else(|| MonarrError::Parse("missing =ypart prefix".into()))?;
    let text = std::str::from_utf8(rest)
        .map_err(|_| MonarrError::Parse("=ypart header is not valid UTF-8".into()))?;

    let mut begin = None;
    let mut end = None;
    for token in text.split_ascii_whitespace() {
        let Some((k, v)) = token.split_once('=') else {
            continue;
        };
        match k {
            "begin" => {
                begin = Some(
                    v.parse::<u64>()
                        .map_err(|_| MonarrError::Parse("invalid =ypart begin=".into()))?,
                );
            }
            "end" => {
                end = Some(
                    v.parse::<u64>()
                        .map_err(|_| MonarrError::Parse("invalid =ypart end=".into()))?,
                );
            }
            _ => {}
        }
    }

    let begin = begin.ok_or_else(|| MonarrError::Parse("=ypart missing begin=".into()))?;
    let end = end.ok_or_else(|| MonarrError::Parse("=ypart missing end=".into()))?;
    if begin == 0 || end < begin {
        return Err(MonarrError::Parse(format!(
            "invalid =ypart range begin={begin} end={end}"
        )));
    }
    Ok(YPartHeader { begin, end })
}

fn parse_yend(line: &[u8]) -> Result<YEndFooter> {
    let rest = line
        .strip_prefix(b"=yend ")
        .ok_or_else(|| MonarrError::Parse("missing =yend prefix".into()))?;
    let text = std::str::from_utf8(rest)
        .map_err(|_| MonarrError::Parse("=yend footer is not valid UTF-8".into()))?;

    let mut footer = YEndFooter::default();
    for token in text.split_ascii_whitespace() {
        let Some((k, v)) = token.split_once('=') else {
            continue;
        };
        match k {
            "size" => {
                footer.size = Some(
                    v.parse::<u64>()
                        .map_err(|_| MonarrError::Parse("invalid =yend size=".into()))?,
                );
            }
            "part" => {
                footer.part = Some(
                    v.parse::<u32>()
                        .map_err(|_| MonarrError::Parse("invalid =yend part=".into()))?,
                );
            }
            "pcrc32" => {
                footer.pcrc32 = Some(
                    u32::from_str_radix(v.trim(), 16)
                        .map_err(|_| MonarrError::Parse("invalid =yend pcrc32=".into()))?,
                );
            }
            "crc32" => {
                footer.crc32 = Some(
                    u32::from_str_radix(v.trim(), 16)
                        .map_err(|_| MonarrError::Parse("invalid =yend crc32=".into()))?,
                );
            }
            _ => {}
        }
    }
    Ok(footer)
}

/// Decode a yEnc v1.3 payload (`=ybegin` .. `=yend`), verifying size, filename, and CRC32.
///
/// Expects lines that have already been NNTP dot-unstuffed (use [`decode_yenc_nntp`] if
/// passing raw dot-stuffed NNTP article lines).
pub fn decode_yenc_segment(input: &[u8]) -> Result<YencSegment> {
    decode_yenc_inner(input, false)
}

/// Decode a raw NNTP-framed yEnc v1.3 payload, applying NNTP dot-unstuffing (`..` -> `.`)
/// on every line before yEnc decoding and CRC32 verification.
pub fn decode_yenc_nntp(input: &[u8]) -> Result<YencSegment> {
    decode_yenc_inner(input, true)
}

fn decode_yenc_inner(input: &[u8], unstuff_nntp: bool) -> Result<YencSegment> {
    let mut begin_hdr: Option<YBeginHeader> = None;
    let mut part_hdr: Option<YPartHeader> = None;
    let mut end_footer: Option<YEndFooter> = None;
    let mut out = Vec::new();
    let mut escape = false;

    for raw_line in input.split(|&b| b == b'\n') {
        let line = raw_line.strip_suffix(b"\r").unwrap_or(raw_line);
        let line = if unstuff_nntp {
            if line == b"." {
                break;
            }
            dot_unstuff_line(line)
        } else {
            line
        };

        if begin_hdr.is_none() {
            if line.starts_with(b"=ybegin ") {
                let hdr = parse_ybegin(line)?;
                let cap = hdr.size.min(MAX_YENC_DECODED_BYTES as u64) as usize;
                out.reserve(cap);
                begin_hdr = Some(hdr);
            }
            continue;
        }

        if line.starts_with(b"=ypart ") {
            if part_hdr.is_some() {
                return Err(MonarrError::Parse("duplicate =ypart header".into()));
            }
            let part = parse_ypart(line)?;
            let expected_len = part.end - part.begin + 1;
            if expected_len > MAX_YENC_DECODED_BYTES as u64 {
                return Err(MonarrError::Parse(format!(
                    "yEnc part size {expected_len} exceeds {MAX_YENC_DECODED_BYTES} byte limit"
                )));
            }
            out.reserve((expected_len as usize).saturating_sub(out.capacity()));
            part_hdr = Some(part);
            continue;
        }

        if line.starts_with(b"=yend ") || line == b"=yend" {
            if escape {
                return Err(MonarrError::Parse(
                    "dangling yEnc escape '=' before =yend".into(),
                ));
            }
            end_footer = Some(if line == b"=yend" {
                YEndFooter::default()
            } else {
                parse_yend(line)?
            });
            break;
        }

        for &b in line {
            if out.len() >= MAX_YENC_DECODED_BYTES {
                return Err(MonarrError::Parse(format!(
                    "decoded yEnc payload exceeds {MAX_YENC_DECODED_BYTES} byte limit"
                )));
            }
            if escape {
                out.push(b.wrapping_sub(64).wrapping_sub(42));
                escape = false;
            } else if b == b'=' {
                escape = true;
            } else {
                out.push(b.wrapping_sub(42));
            }
        }
    }

    let begin_hdr = begin_hdr
        .ok_or_else(|| MonarrError::Parse("yEnc payload missing =ybegin header".into()))?;
    let footer = end_footer
        .ok_or_else(|| MonarrError::Parse("yEnc payload missing =yend footer".into()))?;

    let decoded_len = out.len() as u64;
    if let Some(expected_end_size) = footer.size {
        if decoded_len != expected_end_size {
            return Err(MonarrError::Parse(format!(
                "yEnc decoded size {decoded_len} does not match =yend size={expected_end_size}"
            )));
        }
    }

    let is_multipart = part_hdr.is_some() || begin_hdr.part.is_some();
    if let Some(ref part) = part_hdr {
        let part_len = part.end - part.begin + 1;
        if decoded_len != part_len {
            return Err(MonarrError::Parse(format!(
                "yEnc decoded part length {decoded_len} does not match =ypart range ({part_len})"
            )));
        }
        if part.end > begin_hdr.size {
            return Err(MonarrError::Parse(format!(
                "yEnc =ypart end={} exceeds =ybegin size={}",
                part.end, begin_hdr.size
            )));
        }
    } else if !is_multipart && decoded_len != begin_hdr.size {
        return Err(MonarrError::Parse(format!(
            "yEnc decoded size {decoded_len} does not match =ybegin size={}",
            begin_hdr.size
        )));
    }

    let computed_crc = crc32(&out);
    if is_multipart {
        if let Some(expected_pcrc) = footer.pcrc32 {
            if computed_crc != expected_pcrc {
                return Err(MonarrError::Parse(format!(
                    "yEnc pcrc32 mismatch: expected {expected_pcrc:08x}, got {computed_crc:08x}"
                )));
            }
        }
    } else if let Some(expected_crc) = footer.crc32 {
        if computed_crc != expected_crc {
            return Err(MonarrError::Parse(format!(
                "yEnc crc32 mismatch: expected {expected_crc:08x}, got {computed_crc:08x}"
            )));
        }
    }

    Ok(YencSegment {
        name: begin_hdr.name,
        file_size: begin_hdr.size,
        line_length: begin_hdr.line_length,
        part: begin_hdr.part.or(footer.part),
        total_parts: begin_hdr.total,
        begin: part_hdr.as_ref().map(|p| p.begin),
        end: part_hdr.as_ref().map(|p| p.end),
        crc32: footer.crc32,
        pcrc32: footer.pcrc32,
        data: out,
    })
}

/// Pure-Rust yEnc payload decoder (`=ybegin` .. `=yend`), returning decoded bytes.
pub fn decode_yenc(input: &[u8]) -> Result<Vec<u8>> {
    decode_yenc_segment(input).map(|seg| seg.data)
}

#[cfg(test)]
pub(crate) fn encode_yenc_bytes(data: &[u8], line_len: usize) -> Vec<u8> {
    let mut out = Vec::with_capacity(data.len() + data.len() / 10);
    let mut col = 0usize;
    let limit = line_len.max(16);
    for &b in data {
        let enc = b.wrapping_add(42);
        let needs_escape = matches!(enc, 0x00 | 0x0A | 0x0D | b'=')
            || (col == 0 && enc == b'.');
        if needs_escape {
            out.push(b'=');
            out.push(enc.wrapping_add(64));
            col += 2;
        } else {
            out.push(enc);
            col += 1;
        }
        if col >= limit {
            out.extend_from_slice(b"\r\n");
            col = 0;
        }
    }
    if col > 0 {
        out.extend_from_slice(b"\r\n");
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn crc32_matches_ieee_802_3_vector() {
        assert_eq!(crc32(b"123456789"), 0xCBF4_3926);
    }

    #[test]
    fn decodes_single_part_with_crc32() {
        let payload = b"Hello, Usenet yEnc world!\x00\r\n=test.";
        let crc = crc32(payload);
        let mut raw = format!("=ybegin line=128 size={} name=hello world.bin\r\n", payload.len())
            .into_bytes();
        raw.extend_from_slice(&encode_yenc_bytes(payload, 128));
        raw.extend_from_slice(
            format!("=yend size={} crc32={crc:08x}\r\n", payload.len()).as_bytes(),
        );

        let seg = decode_yenc_segment(&raw).unwrap();
        assert_eq!(seg.name, "hello world.bin");
        assert_eq!(seg.file_size, payload.len() as u64);
        assert_eq!(seg.write_offset(), 0);
        assert_eq!(seg.data, payload);
        assert_eq!(decode_yenc(&raw).unwrap(), payload);
    }

    #[test]
    fn decodes_multipart_and_nntp_dot_unstuffing() {
        let full = b"ABCDEFGHIJ";
        let part1 = &full[0..4];
        let part2 = &full[4..10];
        let pcrc2 = crc32(part2);

        // Force a line starting with '.' by putting a byte whose +42 is '.' (46 - 42 = 4)
        let dot_payload = b"\x04\x04hello";
        let dot_crc = crc32(dot_payload);
        // Manually craft dot-stuffed NNTP body starting with '..' -> unstuffs to '.' (0x04)
        // First byte 0x04+42='.' (dot-stuffed as '..'), second byte 0x04+42='.'
        let mut nntp_raw = format!(
            "=ybegin line=128 size={} name=dot.bin\r\n",
            dot_payload.len()
        )
        .into_bytes();
        nntp_raw.extend_from_slice(b"...hello\r\n"); // Wait: '..' -> '.' (one dot) + '.' + 'hello' => "..." on wire = ".." decoded!
        // Let's fix the encoded 'hello' bytes:
        nntp_raw.truncate(nntp_raw.len() - b"...hello\r\n".len());
        nntp_raw.extend_from_slice(b"...");
        for &b in b"hello" {
            nntp_raw.push(b.wrapping_add(42));
        }
        nntp_raw.extend_from_slice(b"\r\n");
        nntp_raw.extend_from_slice(
            format!("=yend size={} crc32={dot_crc:08x}\r\n.\r\n", dot_payload.len()).as_bytes(),
        );
        let decoded_dot = decode_yenc_nntp(&nntp_raw).unwrap();
        assert_eq!(decoded_dot.data, dot_payload);

        // Also test multipart ypart offsets and pcrc32
        let mut raw_p2 = format!(
            "=ybegin part=2 total=2 line=128 size={} name=multi.bin\r\n=ypart begin=5 end=10\r\n",
            full.len()
        )
        .into_bytes();
        raw_p2.extend_from_slice(&encode_yenc_bytes(part2, 128));
        raw_p2.extend_from_slice(
            format!(
                "=yend size={} part=2 pcrc32={pcrc2:08x} crc32={:08x}\r\n",
                part2.len(),
                crc32(full)
            )
            .as_bytes(),
        );

        let seg2 = decode_yenc_segment(&raw_p2).unwrap();
        assert_eq!(seg2.part, Some(2));
        assert_eq!(seg2.total_parts, Some(2));
        assert_eq!(seg2.begin, Some(5));
        assert_eq!(seg2.end, Some(10));
        assert_eq!(seg2.write_offset(), 4);
        assert_eq!(seg2.data, part2);
        assert_ne!(part1, part2);
    }

    #[test]
    fn rejects_corrupt_crc32_and_pcrc32() {
        let raw_single = b"=ybegin line=128 size=2 name=bad.bin\r\nr\x93\r\n=yend size=2 crc32=deadbeef\r\n";
        let err = decode_yenc_segment(raw_single).unwrap_err();
        assert!(matches!(err, MonarrError::Parse(_)));

        let raw_multi = b"=ybegin part=1 total=2 line=128 size=4 name=bad.bin\r\n=ypart begin=1 end=2\r\nr\x93\r\n=yend size=2 part=1 pcrc32=deadbeef\r\n";
        let err = decode_yenc_segment(raw_multi).unwrap_err();
        assert!(matches!(err, MonarrError::Parse(_)));
    }

    #[test]
    fn rejects_unsafe_filenames() {
        for bad in [
            "",
            "   ",
            ".",
            "..",
            "../evil.bin",
            "../../etc/passwd",
            "/etc/passwd",
            "sub/file.bin",
            "sub\\file.bin",
            "C:\\Windows\\evil.exe",
            "evil\0.bin",
            "a..b.bin",
        ] {
            assert!(
                sanitize_filename(bad).is_err(),
                "expected filename {bad:?} to be rejected"
            );
        }
        assert_eq!(sanitize_filename("Movie.2024.mkv").unwrap(), "Movie.2024.mkv");
        assert_eq!(
            sanitize_filename("My Movie (2024) [1080p].mkv").unwrap(),
            "My Movie (2024) [1080p].mkv"
        );
    }
}
