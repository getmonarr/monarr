//! Read only EBML Header, Segment Info and Tracks. Never search the media
//! payload for a track ID or codec string, and never recurse on input.
use serde_json::{json, Value};

fn uint(bytes: &[u8]) -> Option<u64> {
    if !(1..=8).contains(&bytes.len()) {
        return None;
    }
    Some(bytes.iter().fold(0_u64, |v, b| (v << 8) | u64::from(*b)))
}

fn positive_float(bytes: &[u8]) -> Option<f64> {
    let number = match bytes.len() {
        4 => f32::from_be_bytes(bytes.try_into().ok()?) as f64,
        8 => f64::from_be_bytes(bytes.try_into().ok()?),
        _ => return None,
    };
    (number.is_finite() && number > 0.).then_some(number)
}

fn element_head(data: &mut &[u8]) -> Option<(u32, Option<u64>)> {
    let id_len = data.first()?.leading_zeros() as usize + 1;
    if id_len > 4 {
        return None;
    }
    let id = uint(data.get(..id_len)?)? as u32;
    *data = data.get(id_len..)?;
    let len = data.first()?.leading_zeros() as usize + 1;
    let encoded = uint(data.get(..len)?)?;
    let mask = (1_u64 << (len * 7)) - 1;
    *data = data.get(len..)?;
    // All-ones is an unknown length, valid for the Segment but never a leaf.
    Some((id, (encoded & mask != mask).then_some(encoded & mask)))
}

fn element<'a>(data: &mut &'a [u8]) -> Option<(u32, &'a [u8])> {
    let (id, len) = element_head(data)?;
    let (body, rest) = data.split_at_checked(usize::try_from(len?).ok()?)?;
    *data = rest;
    Some((id, body))
}

fn fields(mut data: &[u8]) -> Option<Vec<(u32, &[u8])>> {
    let mut children = Vec::new();
    while !data.is_empty() {
        if children.len() == 256 {
            return None;
        }
        children.push(element(&mut data)?);
    }
    Some(children)
}

fn text(val: &[u8]) -> Option<&str> {
    if val.len() > 1024 {
        return None;
    }
    Some(std::str::from_utf8(val).ok()?.trim_end_matches('\0'))
}

// DefaultDuration is integral nanoseconds. Only identify a standard rate if
// its exact frame period rounds or truncates to the stored duration.
fn canonical_rate(ns: u64) -> Option<String> {
    for (num, den) in [
        (24_u64, 1_u64),
        (25, 1),
        (30, 1),
        (48, 1),
        (50, 1),
        (60, 1),
        (100, 1),
        (120, 1),
        (24000, 1001),
        (30000, 1001),
        (60000, 1001),
    ] {
        let period = 1_000_000_000 * den;
        if ns == period / num || ns == (period + num / 2) / num {
            return Some(format!("{num}/{den}"));
        }
    }
    None
}

fn stream(body: &[u8], index: usize) -> Option<Value> {
    let children = fields(body)?;
    let field = |id| children.iter().find(|(key, _)| *key == id).map(|(_, b)| *b);
    let kind = uint(field(0x83)?)?;
    let codec = match (kind, text(field(0x86)?)?) {
        (1, "V_MPEG4/ISO/AVC") => "h264",
        (1, "V_MPEGH/ISO/HEVC") => "hevc",
        (1, "V_MPEG4/ISO/ASP" | "V_MPEG4/ISO/SP") => "mpeg4",
        (1, "V_MPEG2") => "mpeg2video",
        (1, "V_VP8") => "vp8",
        (1, "V_VP9") => "vp9",
        (1, "V_AV1") => "av1",
        (2, "A_AAC") => "aac",
        (2, "A_OPUS") => "opus",
        (2, "A_AC3") => "ac3",
        (2, "A_EAC3") => "eac3",
        (2, "A_TRUEHD") => "truehd",
        (2, "A_DTS") => "dts",
        (2, "A_FLAC") => "flac",
        (2, "A_VORBIS") => "vorbis",
        (2, "A_MPEG/L3") => "mp3",
        (17, "S_TEXT/UTF8") => "subrip",
        (17, "S_TEXT/ASS") => "ass",
        (17, "S_TEXT/WEBVTT") => "webvtt",
        (17, "S_HDMV/PGS") => "hdmv_pgs_subtitle",
        (17, "S_VOBSUB") => "dvd_subtitle",
        _ => return None,
    };
    let kind_name = match kind {
        1 => "video",
        2 => "audio",
        _ => "subtitle",
    };
    let mut report = json!({
        "index": index, "codec_type": kind_name, "codec_name": codec,
        "disposition": {
            "default": field(0x88).and_then(uint).unwrap_or(1),
            "forced": field(0x55aa).and_then(uint).unwrap_or(0),
            "hearing_impaired": field(0x55ab).and_then(uint).unwrap_or(0)
        }
    });
    if let Some(language) = field(0x22b59d)
        .or_else(|| field(0x22b59c))
        .and_then(text)
        .filter(|s| !s.is_empty() && *s != "und")
    {
        report["tags"]["language"] = json!(language);
    }
    if let Some(title) = field(0x536e).and_then(text).filter(|s| !s.is_empty()) {
        report["tags"]["title"] = json!(title);
    }
    if kind == 1 {
        for (id, value) in fields(field(0xe0)?)? {
            if matches!(id, 0xb0 | 0xba) {
                let pixels = u32::try_from(uint(value)?).ok()?;
                if pixels == 0 {
                    return None;
                }
                report[if id == 0xb0 { "width" } else { "height" }] = json!(pixels);
            }
        }
        if let Some(rate) = field(0x23e383).and_then(uint).and_then(canonical_rate) {
            report["r_frame_rate"] = json!(rate);
        }
    } else if kind == 2 {
        for (id, value) in fields(field(0xe1)?)? {
            if id == 0x9f {
                report["channels"] = json!(u8::try_from(uint(value)?).ok()?);
            } else if id == 0xb5 || id == 0x78b5 {
                let rate = positive_float(value)?;
                if rate <= 768000. && rate.fract() == 0. {
                    report["sample_rate"] = json!((rate as u32).to_string());
                }
            }
        }
    }
    Some(report)
}

pub(super) fn metadata(head: &[u8], file_len: u64) -> Option<Value> {
    let mut data = head;
    let (0x1a45dfa3, header) = element(&mut data)? else {
        return None;
    };
    let doc_type = fields(header)?.into_iter().find(|(id, _)| *id == 0x4282)?.1;
    if !matches!(text(doc_type)?, "matroska" | "webm") {
        return None;
    }
    let (0x18538067, len) = element_head(&mut data)? else {
        return None;
    };
    if let Some(len) = len {
        if len > file_len.checked_sub((head.len() - data.len()) as u64)? {
            return None;
        }
        data = &data[..data.len().min(usize::try_from(len).ok()?)];
    }
    let mut report = json!({ "format": { "format_name": "matroska,webm" } });
    let mut streams = Vec::new();
    for _ in 0..64 {
        let (id, body) = element(&mut data)?;
        match id {
            0x1549a966 => {
                let mut scale = 1_000_000;
                let mut duration = None;
                for (id, value) in fields(body)? {
                    match id {
                        0x2ad7b1 => scale = uint(value)?,
                        0x4489 => duration = positive_float(value),
                        _ => {}
                    }
                }
                if let Some(ticks) = duration {
                    let seconds = ticks * scale as f64 / 1e9;
                    if seconds.is_finite() && seconds > 0. {
                        report["format"]["duration"] = json!(format!("{seconds:.6}"));
                    }
                }
            }
            0x1654ae6b => {
                for (id, entry) in fields(body)? {
                    if id == 0xae {
                        if streams.len() >= 64 {
                            return None;
                        }
                        streams.push(stream(entry, streams.len())?);
                    }
                }
                break;
            }
            0x1f43b675 => return None,
            _ => {}
        }
    }
    if streams.is_empty() {
        return None;
    }
    report["streams"] = Value::Array(streams);
    Some(report)
}
