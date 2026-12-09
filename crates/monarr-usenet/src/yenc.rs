use monarr_core::{MonarrError, Result};
use std::borrow::Cow;
use std::path::{Component, Path};

/// Maximum decoded yEnc segment size (8 MiB), matching the NNTP segment read cap.
pub const MAX_YENC_DECODED_BYTES: usize = 8 * 1024 * 1024;

/// Decode raw bytes as UTF-8 when valid, falling back to lossless ISO-8859-1 (Latin-1)
/// byte-to-Unicode scalar mapping (`0x00..=0xFF` -> `U+0000..=U+00FF`) so non-UTF-8
/// Usenet headers and filenames never panic or get corrupted to U+FFFD replacement chars.
pub(crate) fn decode_utf8_or_latin1(bytes: &[u8]) -> Cow<'_, str> {
    match std::str::from_utf8(bytes) {
        Ok(s) => Cow::Borrowed(s),
        Err(_) => Cow::Owned(bytes.iter().map(|&b| b as char).collect()),
    }
}

fn parse_strict_u64(v: &str) -> std::result::Result<u64, ()> {
    if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
        return Err(());
    }
    v.parse::<u64>().map_err(|_| ())
}

fn parse_strict_u32(v: &str) -> std::result::Result<u32, ()> {
    if v.is_empty() || !v.bytes().all(|b| b.is_ascii_digit()) {
        return Err(());
    }
    v.parse::<u32>().map_err(|_| ())
}

fn parse_strict_hex_u32(v: &str) -> std::result::Result<u32, ()> {
    let trimmed = v.trim();
    if trimmed.is_empty() || trimmed.len() > 8 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
        return Err(());
    }
    u32::from_str_radix(trimmed, 16).map_err(|_| ())
}

fn find_key_at_whitespace(text: &str, key_eq: &str) -> Option<usize> {
    let bytes = text.as_bytes();
    let mut search_from = 0usize;
    while let Some(rel) = text[search_from..].find(key_eq) {
        let idx = search_from + rel;
        if idx > 0 && bytes[idx - 1].is_ascii_whitespace() {
            return Some(idx);
        }
        search_from = idx + 1;
    }
    None
}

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

fn has_windows_drive_prefix(s: &str) -> bool {
    let bytes = s.as_bytes();
    bytes.len() >= 2 && bytes[0].is_ascii_alphabetic() && bytes[1] == b':'
}

/// Strictly sanitize a yEnc `name=` value into a safe single-component basename.
///
/// Rejects empty names, NUL bytes, directory separators (`/` and `\`), Windows drive
/// prefixes (`C:`), `.` and `..` traversal components, and any non-normal path components,
/// while permitting legitimate ellipsis filenames such as `Show..S01E01.mkv`.
pub fn sanitize_filename(raw: &str) -> Result<String> {
    let trimmed = raw.trim_matches(|c| c == '\r' || c == '\n').trim();
    if trimmed.is_empty()
        || trimmed.contains('\0')
        || trimmed.contains('/')
        || trimmed.contains('\\')
        || trimmed == "."
        || trimmed == ".."
        || has_windows_drive_prefix(trimmed)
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
    size: u64,
    part: Option<u32>,
    pcrc32: Option<u32>,
    crc32: Option<u32>,
}

fn parse_ybegin(line: &[u8]) -> Result<YBeginHeader> {
    let rest = line
        .trim_ascii_end()
        .strip_prefix(b"=ybegin ")
        .ok_or_else(|| MonarrError::Parse("missing =ybegin prefix".into()))?;
    let text_cow = decode_utf8_or_latin1(rest);
    let text = text_cow.trim();

    let (before_name, after_name) = if let Some(after) = text.strip_prefix("name=") {
        ("", after)
    } else if let Some(pos) = find_key_at_whitespace(text, "name=") {
        (&text[..pos], &text[pos + "name=".len()..])
    } else {
        return Err(MonarrError::Parse("=ybegin header missing name=".into()));
    };

    // Support both standard yEnc (`name=` at end with spaces in filename) and unordered keys
    // (`=ybegin name=foo.bin size=10 line=128`) as well as optional quoted `name="..."`.
    let (raw_name, trailing_tokens): (&str, Vec<&str>) =
        if let Some(quoted_rest) = after_name.strip_prefix('"') {
            if let Some(end_quote) = quoted_rest.find('"') {
                let name_part = &quoted_rest[..end_quote];
                let rem = quoted_rest[end_quote + 1..].trim();
                (name_part, rem.split_ascii_whitespace().collect())
            } else {
                (after_name, Vec::new())
            }
        } else {
            let mut name_slice = after_name.trim_end();
            let mut trailing = Vec::new();
            loop {
                let trimmed = name_slice.trim_end();
                let Some(last_ws) = trimmed.rfind(|c: char| c.is_ascii_whitespace()) else {
                    break;
                };
                let candidate = &trimmed[last_ws + 1..];
                if let Some((k, _)) = candidate.split_once('=') {
                    if matches!(k, "line" | "size" | "part" | "total") {
                        trailing.push(candidate);
                        name_slice = &trimmed[..last_ws];
                        continue;
                    }
                }
                break;
            }
            trailing.reverse();
            (name_slice, trailing)
        };

    let name = sanitize_filename(raw_name)?;
    let mut line_length = None;
    let mut size = None;
    let mut part = None;
    let mut total = None;

    for token in before_name
        .split_ascii_whitespace()
        .chain(trailing_tokens.into_iter())
    {
        let Some((k, v)) = token.split_once('=') else {
            continue;
        };
        match k {
            "line" => {
                if line_length.is_some() {
                    return Err(MonarrError::Parse("duplicate =ybegin line=".into()));
                }
                let val = parse_strict_u64(v)
                    .map_err(|_| MonarrError::Parse("invalid =ybegin line=".into()))?;
                if val == 0 {
                    return Err(MonarrError::Parse("=ybegin line= must be > 0".into()));
                }
                line_length = Some(val);
            }
            "size" => {
                if size.is_some() {
                    return Err(MonarrError::Parse("duplicate =ybegin size=".into()));
                }
                let val = parse_strict_u64(v)
                    .map_err(|_| MonarrError::Parse("invalid =ybegin size=".into()))?;
                if val == 0 {
                    return Err(MonarrError::Parse("=ybegin size= must be > 0".into()));
                }
                size = Some(val);
            }
            "part" => {
                if part.is_some() {
                    return Err(MonarrError::Parse("duplicate =ybegin part=".into()));
                }
                let val = parse_strict_u32(v)
                    .map_err(|_| MonarrError::Parse("invalid =ybegin part=".into()))?;
                if val == 0 {
                    return Err(MonarrError::Parse("=ybegin part= must be > 0".into()));
                }
                part = Some(val);
            }
            "total" => {
                if total.is_some() {
                    return Err(MonarrError::Parse("duplicate =ybegin total=".into()));
                }
                let val = parse_strict_u32(v)
                    .map_err(|_| MonarrError::Parse("invalid =ybegin total=".into()))?;
                if val == 0 {
                    return Err(MonarrError::Parse("=ybegin total= must be > 0".into()));
                }
                total = Some(val);
            }
            _ => {}
        }
    }

    let size = size.ok_or_else(|| MonarrError::Parse("=ybegin header missing size=".into()))?;
    if let (Some(p), Some(t)) = (part, total) {
        if p > t {
            return Err(MonarrError::Parse(format!(
                "=ybegin part={p} exceeds total={t}"
            )));
        }
    }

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
        .trim_ascii_end()
        .strip_prefix(b"=ypart ")
        .ok_or_else(|| MonarrError::Parse("missing =ypart prefix".into()))?;
    let text = decode_utf8_or_latin1(rest);

    let mut begin = None;
    let mut end = None;
    for token in text.split_ascii_whitespace() {
        let Some((k, v)) = token.split_once('=') else {
            continue;
        };
        match k {
            "begin" => {
                if begin.is_some() {
                    return Err(MonarrError::Parse("duplicate =ypart begin=".into()));
                }
                begin = Some(
                    parse_strict_u64(v)
                        .map_err(|_| MonarrError::Parse("invalid =ypart begin=".into()))?,
                );
            }
            "end" => {
                if end.is_some() {
                    return Err(MonarrError::Parse("duplicate =ypart end=".into()));
                }
                end = Some(
                    parse_strict_u64(v)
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
    let part_len = end
        .checked_sub(begin)
        .and_then(|d| d.checked_add(1))
        .ok_or_else(|| MonarrError::Parse("=ypart range arithmetic overflow".into()))?;
    if part_len > MAX_YENC_DECODED_BYTES as u64 {
        return Err(MonarrError::Parse(format!(
            "yEnc part size {part_len} exceeds {MAX_YENC_DECODED_BYTES} byte limit"
        )));
    }
    Ok(YPartHeader { begin, end })
}

fn parse_yend(line: &[u8]) -> Result<YEndFooter> {
    let rest = line
        .trim_ascii_end()
        .strip_prefix(b"=yend ")
        .ok_or_else(|| MonarrError::Parse("missing =yend prefix".into()))?;
    let text = decode_utf8_or_latin1(rest);

    let mut size = None;
    let mut part = None;
    let mut pcrc32 = None;
    let mut crc32 = None;
    for token in text.split_ascii_whitespace() {
        let Some((k, v)) = token.split_once('=') else {
            continue;
        };
        match k {
            "size" => {
                if size.is_some() {
                    return Err(MonarrError::Parse("duplicate =yend size=".into()));
                }
                let val = parse_strict_u64(v)
                    .map_err(|_| MonarrError::Parse("invalid =yend size=".into()))?;
                if val == 0 {
                    return Err(MonarrError::Parse("=yend size= must be > 0".into()));
                }
                size = Some(val);
            }
            "part" => {
                if part.is_some() {
                    return Err(MonarrError::Parse("duplicate =yend part=".into()));
                }
                let val = parse_strict_u32(v)
                    .map_err(|_| MonarrError::Parse("invalid =yend part=".into()))?;
                if val == 0 {
                    return Err(MonarrError::Parse("=yend part= must be > 0".into()));
                }
                part = Some(val);
            }
            "pcrc32" => {
                if pcrc32.is_some() {
                    return Err(MonarrError::Parse("duplicate =yend pcrc32=".into()));
                }
                pcrc32 = Some(
                    parse_strict_hex_u32(v)
                        .map_err(|_| MonarrError::Parse("invalid =yend pcrc32=".into()))?,
                );
            }
            "crc32" => {
                if crc32.is_some() {
                    return Err(MonarrError::Parse("duplicate =yend crc32=".into()));
                }
                crc32 = Some(
                    parse_strict_hex_u32(v)
                        .map_err(|_| MonarrError::Parse("invalid =yend crc32=".into()))?,
                );
            }
            _ => {}
        }
    }
    let size = size.ok_or_else(|| MonarrError::Parse("=yend footer missing size=".into()))?;
    Ok(YEndFooter {
        size,
        part,
        pcrc32,
        crc32,
    })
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
        let header_line = line.trim_ascii_end();

        if begin_hdr.is_none() {
            if header_line.starts_with(b"=ybegin ") || header_line == b"=ybegin" {
                let hdr = parse_ybegin(header_line)?;
                let cap = hdr.size.min(MAX_YENC_DECODED_BYTES as u64) as usize;
                out.reserve(cap);
                begin_hdr = Some(hdr);
            } else if header_line.starts_with(b"=ypart ")
                || header_line == b"=ypart"
                || header_line.starts_with(b"=yend ")
                || header_line == b"=yend"
            {
                return Err(MonarrError::Parse(
                    "yEnc =ypart or =yend encountered before =ybegin".into(),
                ));
            }
            continue;
        }

        if header_line.starts_with(b"=ypart ") || header_line == b"=ypart" {
            if part_hdr.is_some() {
                return Err(MonarrError::Parse("duplicate =ypart header".into()));
            }
            let part = parse_ypart(header_line)?;
            if let Some(ref b_hdr) = begin_hdr {
                if part.end > b_hdr.size {
                    return Err(MonarrError::Parse(format!(
                        "yEnc =ypart end={} exceeds =ybegin size={}",
                        part.end, b_hdr.size
                    )));
                }
            }
            let expected_len = part
                .end
                .checked_sub(part.begin)
                .and_then(|d| d.checked_add(1))
                .ok_or_else(|| MonarrError::Parse("=ypart range arithmetic overflow".into()))?;
            out.reserve((expected_len as usize).saturating_sub(out.capacity()));
            part_hdr = Some(part);
            continue;
        }

        if header_line.starts_with(b"=yend ") || header_line == b"=yend" {
            if escape {
                return Err(MonarrError::Parse(
                    "dangling yEnc escape '=' before =yend".into(),
                ));
            }
            end_footer = Some(parse_yend(header_line)?);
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
    let footer =
        end_footer.ok_or_else(|| MonarrError::Parse("yEnc payload missing =yend footer".into()))?;

    if let (Some(bp), Some(fp)) = (begin_hdr.part, footer.part) {
        if bp != fp {
            return Err(MonarrError::Parse(format!(
                "yEnc part mismatch: =ybegin part={bp} vs =yend part={fp}"
            )));
        }
    }

    let decoded_len = out.len() as u64;
    if decoded_len != footer.size {
        return Err(MonarrError::Parse(format!(
            "yEnc decoded size {decoded_len} does not match =yend size={}",
            footer.size
        )));
    }

    let is_multipart = part_hdr.is_some() || begin_hdr.part.is_some();
    if let Some(ref part) = part_hdr {
        let part_len = part
            .end
            .checked_sub(part.begin)
            .and_then(|d| d.checked_add(1))
            .ok_or_else(|| MonarrError::Parse("=ypart range arithmetic overflow".into()))?;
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
        let needs_escape = matches!(enc, 0x00 | 0x0A | 0x0D | b'=') || (col == 0 && enc == b'.');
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
        let mut raw = format!(
            "=ybegin line=128 size={} name=hello world.bin\r\n",
            payload.len()
        )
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
            format!(
                "=yend size={} crc32={dot_crc:08x}\r\n.\r\n",
                dot_payload.len()
            )
            .as_bytes(),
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
        let raw_single =
            b"=ybegin line=128 size=2 name=bad.bin\r\nr\x93\r\n=yend size=2 crc32=deadbeef\r\n";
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
            "C:evil.bin",
            "evil\0.bin",
        ] {
            assert!(
                sanitize_filename(bad).is_err(),
                "expected filename {bad:?} to be rejected"
            );
        }
        assert_eq!(
            sanitize_filename("Movie.2024.mkv").unwrap(),
            "Movie.2024.mkv"
        );
        assert_eq!(
            sanitize_filename("My Movie (2024) [1080p].mkv").unwrap(),
            "My Movie (2024) [1080p].mkv"
        );
        assert_eq!(
            sanitize_filename("Show..S01E01.mkv").unwrap(),
            "Show..S01E01.mkv"
        );
        assert_eq!(
            sanitize_filename("Title...2024.mkv").unwrap(),
            "Title...2024.mkv"
        );
    }

    #[test]
    fn decodes_latin1_headers_without_corrupting_iso8859_1_bytes() {
        let payload = b"Hi";
        let crc = crc32(payload);
        // Raw ISO-8859-1 bytes: 0xE9 ('é'), 0xFC ('ü'), 0xF1 ('ñ')
        let mut raw = Vec::new();
        raw.extend_from_slice(b"=ybegin line=128 size=2 name=Caf\xe9 \xfcber\xf1.bin\r\n");
        raw.extend_from_slice(b"r\x93\r\n");
        raw.extend_from_slice(format!("=yend size=2 crc32={crc:08x}\r\n").as_bytes());

        let seg = decode_yenc_segment(&raw).unwrap();
        assert_eq!(seg.name, "Café überñ.bin");
        assert!(!seg.name.contains('\u{FFFD}'));
        assert_eq!(seg.data, payload);

        // Traversal with Latin-1 bytes is still rejected by sanitize_filename
        let mut bad_raw = Vec::new();
        bad_raw.extend_from_slice(b"=ybegin line=128 size=2 name=../Caf\xe9.bin\r\n");
        bad_raw.extend_from_slice(b"r\x93\r\n");
        bad_raw.extend_from_slice(format!("=yend size=2 crc32={crc:08x}\r\n").as_bytes());
        assert!(decode_yenc_segment(&bad_raw).is_err());
    }

    #[test]
    fn handles_unordered_keys_trailing_whitespace_missing_zero_sizes_and_overflow() {
        let payload = b"Hi";
        let crc = crc32(payload);

        // Unordered =ybegin / =ypart / =yend keys + trailing whitespace
        let mut unordered = Vec::new();
        unordered.extend_from_slice(
            b"=ybegin name=My Unordered File.bin part=1 total=1 size=2 line=128   \t \r\n",
        );
        unordered.extend_from_slice(b"=ypart end=2 begin=1   \r\n");
        unordered.extend_from_slice(b"r\x93\r\n");
        unordered
            .extend_from_slice(format!("=yend pcrc32={crc:08x} part=1 size=2   \r\n").as_bytes());
        let seg = decode_yenc_segment(&unordered).unwrap();
        assert_eq!(seg.name, "My Unordered File.bin");
        assert_eq!(seg.part, Some(1));
        assert_eq!(seg.total_parts, Some(1));
        assert_eq!(seg.begin, Some(1));
        assert_eq!(seg.end, Some(2));
        assert_eq!(seg.data, payload);

        // Reject missing/zero sizes and overflow ranges
        for bad_yenc in [
            b"=ybegin line=128 size=0 name=zero.bin\r\nr\x93\r\n=yend size=2\r\n".as_slice(),
            b"=ybegin line=128 name=nosize.bin\r\nr\x93\r\n=yend size=2\r\n".as_slice(),
            b"=ybegin line=128 size=2 name=noendsize.bin\r\nr\x93\r\n=yend\r\n".as_slice(),
            b"=ybegin line=128 size=2 name=zeroend.bin\r\nr\x93\r\n=yend size=0\r\n".as_slice(),
            b"=ybegin line=0 size=2 name=zeroline.bin\r\nr\x93\r\n=yend size=2\r\n".as_slice(),
            b"=ybegin part=2 total=1 line=128 size=2 name=badpart.bin\r\n=ypart begin=1 end=2\r\nr\x93\r\n=yend size=2 part=2\r\n".as_slice(),
            b"=ybegin part=1 total=1 line=128 size=18446744073709551615 name=overflow.bin\r\n=ypart begin=1 end=18446744073709551615\r\nr\x93\r\n=yend size=2 part=1\r\n".as_slice(),
            b"=ypart begin=1 end=2\r\n=ybegin line=128 size=2 name=order.bin\r\nr\x93\r\n=yend size=2\r\n".as_slice(),
        ] {
            assert!(
                decode_yenc_segment(bad_yenc).is_err(),
                "expected yEnc error for {:?}",
                String::from_utf8_lossy(bad_yenc)
            );
        }
    }
}
