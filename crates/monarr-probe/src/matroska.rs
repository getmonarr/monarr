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

enum TrackParse {
    Stream(Value),
    Skip,
    Malformed,
}

fn stream(body: &[u8], index: usize) -> TrackParse {
    let Some(children) = fields(body) else {
        return TrackParse::Malformed;
    };
    let field = |id| children.iter().find(|(key, _)| *key == id).map(|(_, b)| *b);
    let Some(kind) = field(0x83).and_then(uint) else {
        return TrackParse::Malformed;
    };
    let Some(codec_id) = field(0x86).and_then(text) else {
        return TrackParse::Malformed;
    };
    let codec = match (kind, codec_id) {
        (1, "V_MPEG4/ISO/AVC") => "h264",
        (1, "V_MPEGH/ISO/HEVC") => "hevc",
        (1, "V_MPEG4/ISO/ASP" | "V_MPEG4/ISO/SP") => "mpeg4",
        (1, "V_MPEG2") => "mpeg2video",
        (1, "V_VP8") => "vp8",
        (1, "V_VP9") => "vp9",
        (1, "V_AV1") => "av1",
        (2, "A_AAC" | "A_AAC/MPEG4/LC") => "aac",
        (2, "A_OPUS") => "opus",
        (2, "A_AC3") => "ac3",
        (2, "A_EAC3") => "eac3",
        (2, "A_TRUEHD") => "truehd",
        (2, "A_DTS") => "dts",
        (2, "A_FLAC") => "flac",
        (2, "A_VORBIS") => "vorbis",
        (2, "A_MPEG/L3") => "mp3",
        (2, "A_PCM/INT/LIT") => {
            let Some(audio_fields) = field(0xe1).and_then(fields) else {
                return TrackParse::Malformed;
            };
            let Some((_, bits_raw)) = audio_fields.into_iter().find(|(id, _)| *id == 0x6264) else {
                return TrackParse::Malformed;
            };
            let Some(bits) = uint(bits_raw) else {
                return TrackParse::Malformed;
            };
            match bits {
                16 => "pcm_s16le",
                24 => "pcm_s24le",
                32 => "pcm_s32le",
                _ => return TrackParse::Skip,
            }
        }
        (17, "S_TEXT/UTF8") => "subrip",
        (17, "S_TEXT/ASS") => "ass",
        (17, "S_TEXT/SSA") => "ssa",
        (17, "S_TEXT/WEBVTT") => "webvtt",
        (17, "S_HDMV/PGS") => "hdmv_pgs_subtitle",
        (17, "S_VOBSUB") => "dvd_subtitle",
        _ => return TrackParse::Skip,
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
        let Some(video_fields) = field(0xe0).and_then(fields) else {
            return TrackParse::Malformed;
        };
        for (id, value) in video_fields {
            if id == 0x55b0 {
                let Some(color_fields) = fields(value) else {
                    return TrackParse::Malformed;
                };
                for (key, data) in color_fields {
                    let Some(code) = uint(data) else {
                        return TrackParse::Malformed;
                    };
                    match key {
                        0x55ba => super::color_field(&mut report, "color_transfer", code),
                        0x55bb => super::color_field(&mut report, "color_primaries", code),
                        0x55b1 => super::color_field(&mut report, "color_space", code),
                        0x55b2 => report["bits_per_raw_sample"] = json!(code.to_string()),
                        _ => {}
                    }
                }
            }
            if matches!(id, 0xb0 | 0xba) {
                let Some(pixels) = uint(value).and_then(|v| u32::try_from(v).ok()) else {
                    return TrackParse::Malformed;
                };
                if pixels == 0 {
                    return TrackParse::Malformed;
                }
                report[if id == 0xb0 { "width" } else { "height" }] = json!(pixels);
            }
        }
        if let Some(rate) = field(0x23e383).and_then(uint).and_then(canonical_rate) {
            report["r_frame_rate"] = json!(rate);
        }
    } else if kind == 2 {
        let Some(audio_fields) = field(0xe1).and_then(fields) else {
            return TrackParse::Malformed;
        };
        for (id, value) in audio_fields {
            if id == 0x9f {
                let Some(ch) = uint(value).and_then(|v| u8::try_from(v).ok()) else {
                    return TrackParse::Malformed;
                };
                report["channels"] = json!(ch);
            } else if id == 0xb5 || id == 0x78b5 {
                let Some(rate) = positive_float(value) else {
                    return TrackParse::Malformed;
                };
                if rate <= 768000. && rate.fract() == 0. {
                    report["sample_rate"] = json!((rate as u32).to_string());
                }
            }
        }
        // Opus input-rate metadata can describe the source before encoding.
        // Use the decoder's 48 kHz clock for pre-skip and duration checks.
        if codec == "opus" {
            report["sample_rate"] = json!("48000");
        }
    }
    TrackParse::Stream(report)
}

/// True only if a mandatory EBML header or a finite Matroska/WebM Segment
/// extends past the physical file. A short inspection buffer, unknown Segment
/// length or an unsupported document type is never enough to prove this.
pub fn matroska_declared_truncation(head: &[u8], file_len: u64) -> bool {
    if !head.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) || head.len() as u64 > file_len {
        return false;
    }
    let Some(&size) = head.get(4) else {
        return file_len == 4;
    };
    if size != 0 && file_len < 5 + u64::from(size.leading_zeros()) {
        return true;
    }
    let mut data = head;
    let Some((0x1a45dfa3, Some(len))) = element_head(&mut data) else {
        return false;
    };
    if len > file_len - (head.len() - data.len()) as u64 {
        return true;
    }
    let Some((_, rest, Some(segment))) = segment_header(head) else {
        return false;
    };
    segment > file_len - (head.len() - rest.len()) as u64
}

fn segment_header(head: &[u8]) -> Option<(&str, &[u8], Option<u64>)> {
    let mut data = head;
    let (0x1a45dfa3, header) = element(&mut data)? else {
        return None;
    };
    let doc_type = text(fields(header)?.into_iter().find(|(id, _)| *id == 0x4282)?.1)?;
    if !matches!(doc_type, "matroska" | "webm") {
        return None;
    }
    let (0x18538067, len) = element_head(&mut data)? else {
        return None;
    };
    Some((doc_type, data, len))
}

pub(super) fn metadata(head: &[u8], file_len: u64) -> Option<Value> {
    let (doc_type, mut data, len) = segment_header(head)?;
    if let Some(len) = len {
        if len > file_len.checked_sub((head.len() - data.len()) as u64)? {
            return None;
        }
        data = &data[..len.min(data.len() as u64) as usize];
    }
    let format = if doc_type == "webm" {
        "webm"
    } else {
        "matroska,webm"
    };
    let mut report = json!({ "format": { "format_name": format } });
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
                let mut track_idx = 0usize;
                let mut skipped_any = false;
                for (id, entry) in fields(body)? {
                    if id == 0xae {
                        if track_idx >= 64 {
                            return None;
                        }
                        match stream(entry, track_idx) {
                            TrackParse::Stream(s) => streams.push(s),
                            TrackParse::Skip => skipped_any = true,
                            TrackParse::Malformed => return None,
                        }
                        track_idx += 1;
                    }
                }
                if skipped_any
                    && !streams
                        .iter()
                        .any(|s| matches!(s["codec_type"].as_str(), Some("video" | "audio")))
                {
                    return None;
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

// Require a single bounded segment, one track table and actual cluster data.
// Unknown-sized children cannot establish a complete stream inventory.
pub(super) fn inventory(file: &mut std::fs::File, head: &[u8], len: u64, doc: &mut Value) -> bool {
    checked_inventory(file, head, len, doc, false)
}

fn checked_inventory(
    file: &mut std::fs::File,
    mut head: &[u8],
    len: u64,
    doc: &mut Value,
    retag: bool,
) -> bool {
    use std::io::{Read, Seek, SeekFrom};
    let start = head.len();
    let Some((0x1a45dfa3, _)) = element(&mut head) else {
        return false;
    };
    let Some((0x18538067, Some(size))) = element_head(&mut head) else {
        return false;
    };
    let mut pos = (start - head.len()) as u64;
    if pos.checked_add(size) != Some(len) {
        return false;
    }
    let mut tracks = false;
    let mut clusters = 0usize;
    let mut attachments = false;
    // At 1 µs per tick a signed 16-bit block offset spans only about
    // 32 ms in either direction. A normal film can have hundreds of
    // thousands of clusters. Keep the metadata limit independent and
    // enforce the same four-million-sample ceiling as the native copier.
    let mut metadata = 0usize;
    let mut window = [0u8; 4096];
    let mut window_end = 0u64;
    let mut window_start = 0u64;
    let mut ahead = 12;
    let mut header_budget = 256 * 1024 * 1024u64;
    while pos < len {
        let n = (len - pos).min(12);
        if window_end < pos + n {
            // Read ahead through runs of tiny clusters, but skip large
            // encoded frames without reading their payloads.
            let count = (len - pos).min(ahead);
            if count > header_budget
                || file.seek(SeekFrom::Start(pos)).is_err()
                || file.read_exact(&mut window[..count as usize]).is_err()
            {
                return false;
            }
            header_budget -= count;
            window_start = pos;
            window_end = pos + count;
        }
        let offset = (pos - window_start) as usize;
        let mut data = &window[offset..offset + n as usize];
        let Some((id, Some(size))) = element_head(&mut data) else {
            return false;
        };
        pos += n - data.len() as u64;
        if size > len - pos {
            return false;
        }
        ahead = if size < 128 { window.len() as u64 } else { 12 };
        if id == 0x1f43b675 {
            clusters += 1;
            if size == 0 || clusters > 4_000_000 {
                return false;
            }
        } else {
            metadata += 1;
            if metadata > 32768 {
                return false;
            }
        }
        match id {
            // A segment-wide CRC or signature covers bytes outside Tracks.
            0xbf | 0x1b538667 if retag => return false,
            0x1654ae6b if tracks => return false,
            0x1654ae6b => tracks = true,
            0x18538067 => return false,
            0x1941a469 => {
                if attachments || size > 32 * 1024 * 1024 {
                    return false;
                }
                attachments = true;
                let mut data = vec![0; size as usize];
                if file.seek(SeekFrom::Start(pos)).is_err()
                    || file.read_exact(&mut data).is_err()
                    || add_attachments(doc, &data).is_none()
                {
                    return false;
                }
            }
            _ => {}
        }
        pos += size;
    }
    tracks && clusters > 0
}

#[test]
fn native_inventory_many_microsecond_clusters_keeps_metadata_checks() {
    use std::io::Write;
    let tracks = b"\x16\x54\xae\x6b\x80";
    let cluster = b"\x1f\x43\xb6\x75\x83\xe7\x81\x00";
    let mut body = tracks.to_vec();
    body.extend_from_slice(&cluster.repeat(32_769));
    for duplicate in [false, true] {
        if duplicate {
            body.extend_from_slice(tracks);
        }
        let mut bytes = b"\x1a\x45\xdf\xa3\x80\x18\x53\x80\x67".to_vec();
        bytes.extend_from_slice(&(0x1000_0000 | body.len() as u32).to_be_bytes());
        bytes.extend_from_slice(&body);
        let mut file = tempfile::tempfile().unwrap();
        file.write_all(&bytes).unwrap();
        assert_eq!(
            inventory(
                &mut file,
                &bytes[..64],
                bytes.len() as u64,
                &mut Value::Null
            ),
            !duplicate
        );
    }
}

// RFC 8794 section 11.3.1 specifies IEEE CRC-32, stored little-endian.
// Check only a bounded Tracks table or TrackEntry, never the media payload.
fn crc32(bytes: &[u8]) -> [u8; 4] {
    let mut crc = !0u32;
    for &byte in bytes {
        crc ^= u32::from(byte);
        for _ in 0..8 {
            crc = (crc >> 1) ^ (0xedb88320 & 0u32.wrapping_sub(crc & 1));
        }
    }
    (!crc).to_le_bytes()
}

// A CRC must be the first child and must match the unedited input. Update
// nested checksums before computing a checksum that encloses them.
fn refresh_crc(before: &[u8], after: &mut [u8]) -> Option<()> {
    let list = fields(before)?;
    let mut checks = list.iter().enumerate().filter(|(_, (id, _))| *id == 0xbf);
    if let Some((index, (_, value))) = checks.next() {
        if index != 0 || checks.next().is_some() || value.len() != 4 {
            return None;
        }
        let start = value.as_ptr() as usize - before.as_ptr() as usize;
        if crc32(&before[start + 4..]) != *value {
            return None;
        }
        let crc = crc32(&after[start + 4..]);
        after[start..start + 4].copy_from_slice(&crc);
    }
    Some(())
}

fn tagged_tracks(tracks: &[u8], language: [u8; 3]) -> Option<Vec<u8>> {
    let mut changed = tracks.to_vec();
    let mut audio = false;
    for (id, entry) in fields(tracks)? {
        if matches!(id, 0xbf | 0xec) {
            continue;
        }
        if id != 0xae {
            return None;
        }
        let children = fields(entry)?;
        let mut kinds = children.iter().filter(|(id, _)| *id == 0x83);
        let kind = uint(kinds.next()?.1)?;
        if kinds.next().is_some() {
            return None;
        }
        if kind != 2 {
            continue;
        }
        if audio {
            return None;
        }
        audio = true;
        let pos = entry.as_ptr() as usize - tracks.as_ptr() as usize;
        let updated = &mut changed[pos..pos + entry.len()];
        let mut legacy = false;
        let mut bcp47 = false;
        for (field, old) in children {
            // Both tags may occur. BCP 47 takes precedence, so only change
            // one when the other is absent or can be updated consistently.
            let replacement: &[u8] = match field {
                0x22b59c if !legacy => {
                    legacy = true;
                    &language
                }
                0x22b59d if !bcp47 && language == *b"rus" => {
                    bcp47 = true;
                    b"ru"
                }
                0x22b59c | 0x22b59d => return None,
                _ => continue,
            };
            if old.len() < replacement.len()
                || !text(old)?
                    .bytes()
                    .all(|c| c.is_ascii_alphanumeric() || c == b'-')
            {
                return None;
            }
            let start = old.as_ptr() as usize - entry.as_ptr() as usize;
            let tag = &mut updated[start..start + old.len()];
            tag.fill(0);
            tag[..replacement.len()].copy_from_slice(replacement);
        }
        if !(legacy || bcp47) {
            return None;
        }
        refresh_crc(entry, updated)?;
    }
    if !audio {
        return None;
    }
    refresh_crc(tracks, &mut changed)?;
    Some(changed)
}

/// Return an exact-length edit for the single Tracks element. Keep file
/// offsets, cue positions and every encoded packet unchanged.
pub(super) fn audio_language_patch(
    file: &mut std::fs::File,
    len: u64,
    language: [u8; 3],
) -> Option<(u64, Vec<u8>)> {
    use std::io::Seek;
    file.rewind().ok()?;
    let header = super::probe_header_from_start(file, len).ok()?;
    let mut doc = header.partial?;
    if !checked_inventory(file, &header.prefix, len, &mut doc, true) {
        return None;
    }
    let mut data = &header.prefix[..];
    element(&mut data)?;
    element_head(&mut data)?;
    for _ in 0..64 {
        let (id, body) = element(&mut data)?;
        if id == 0x1654ae6b {
            let at = body.as_ptr() as usize - header.prefix.as_ptr() as usize;
            return Some((at as u64, tagged_tracks(body, language)?));
        }
    }
    None
}

#[test]
fn speech_retag_checks_nested_crcs_and_rejects_ambiguous_audio() {
    fn protected(data: &[u8]) -> Vec<u8> {
        [b"\xbf\x84".as_slice(), &crc32(data), data].concat()
    }
    let entry = protected(b"\x83\x81\x02\x22\xb5\x9c\x83eng\x22\xb5\x9d\x82en");
    let track = [[0xae, 0x80 | entry.len() as u8].as_slice(), &entry].concat();
    let mut tracks = protected(&track);
    let changed = tagged_tracks(&tracks, *b"rus").unwrap();
    assert!(changed.ends_with(b"\x83rus\x22\xb5\x9d\x82ru"));
    // Applying the same edit verifies both stored checksums.
    assert_eq!(tagged_tracks(&changed, *b"rus").unwrap(), changed);
    tracks[2] ^= 1;
    assert!(tagged_tracks(&tracks, *b"rus").is_none());
    assert!(tagged_tracks(&track.repeat(2), *b"rus").is_none());
}

// Record the inventory only. Attachment names never become filesystem paths.
fn add_attachments(doc: &mut Value, bytes: &[u8]) -> Option<()> {
    let streams = doc["streams"].as_array_mut()?;
    for (id, body) in fields(bytes)? {
        if matches!(id, 0xbf | 0xec) {
            continue;
        }
        if id != 0x61a7 || streams.len() >= 64 {
            return None;
        }
        let children = fields(body)?;
        let field = |key| {
            let mut values = children.iter().filter(|(id, _)| *id == key);
            let (_, value) = values.next()?;
            values.next().is_none().then_some(*value)
        };
        let name = text(field(0x466e)?)?;
        let mime = text(field(0x4660)?)?;
        let size = field(0x465c)?.len();
        if size == 0 || name.len() > 4096 || mime.len() > 255 {
            return None;
        }
        let codec = match mime {
            "application/x-truetype-font" | "font/ttf" | "application/x-font-ttf" => "ttf",
            "application/vnd.ms-opentype" | "font/otf" => "otf",
            "image/jpeg" => "mjpeg",
            "image/png" => "png",
            _ => "unknown",
        };
        streams.push(json!({"index":streams.len(),"codec_type":"attachment","codec_name":codec,"extradata_size":size,"tags":{"filename":name,"mimetype":mime}}));
    }
    Some(())
}

#[test]
fn matroska_metadata_skips_auxiliary_and_unknown_tracks_when_valid_av_exists() {
    fn ebml_el(id: &[u8], payload: &[u8]) -> Vec<u8> {
        assert!(payload.len() < 127);
        let mut out = Vec::with_capacity(id.len() + 1 + payload.len());
        out.extend_from_slice(id);
        out.push(0x80 | (payload.len() as u8));
        out.extend_from_slice(payload);
        out
    }

    let ebml_hdr = ebml_el(
        &[0x1a, 0x45, 0xdf, 0xa3],
        &ebml_el(&[0x42, 0x82], b"matroska"),
    );
    // Track 0: unknown auxiliary metadata track (TrackType = 0x21, CodecID = D_WEBVTT/METADATA)
    let aux_track = ebml_el(
        &[0xae],
        &[
            ebml_el(&[0x83], &[0x21]),
            ebml_el(&[0x86], b"D_WEBVTT/METADATA"),
        ]
        .concat(),
    );
    // Track 1: unknown DVB subtitle track (TrackType = 0x11, CodecID = S_DVBSUB)
    let dvb_sub = ebml_el(
        &[0xae],
        &[ebml_el(&[0x83], &[0x11]), ebml_el(&[0x86], b"S_DVBSUB")].concat(),
    );
    // Track 2: valid H.264 video track (1920x1080)
    let video_settings = ebml_el(
        &[0xe0],
        &[
            ebml_el(&[0xb0], &1920u16.to_be_bytes()),
            ebml_el(&[0xba], &1080u16.to_be_bytes()),
        ]
        .concat(),
    );
    let vid_track = ebml_el(
        &[0xae],
        &[
            ebml_el(&[0x83], &[0x01]),
            ebml_el(&[0x86], b"V_MPEG4/ISO/AVC"),
            video_settings,
        ]
        .concat(),
    );
    // Track 3: valid SRT subtitle track (container track index must stay 3!)
    let srt_track = ebml_el(
        &[0xae],
        &[ebml_el(&[0x83], &[0x11]), ebml_el(&[0x86], b"S_TEXT/UTF8")].concat(),
    );
    let tracks_el = ebml_el(
        &[0x16, 0x54, 0xae, 0x6b],
        &[aux_track, dvb_sub, vid_track, srt_track].concat(),
    );
    let seg = [
        vec![0x18, 0x53, 0x80, 0x67],
        (0x1000_0000 | (tracks_el.len() as u32))
            .to_be_bytes()
            .to_vec(),
        tracks_el,
    ]
    .concat();
    let doc = [ebml_hdr, seg].concat();

    let parsed = metadata(&doc, doc.len() as u64).expect("valid AV tracks should parse");
    let streams = parsed["streams"].as_array().unwrap();
    assert_eq!(streams.len(), 2);
    assert_eq!(streams[0]["codec_name"], "h264");
    assert_eq!(streams[0]["index"], 2);
    assert_eq!(streams[1]["codec_name"], "subrip");
    assert_eq!(streams[1]["index"], 3);
}
