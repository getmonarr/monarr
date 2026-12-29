//! Bounded MPEG Layer III inventory. Verify frame boundaries and reconcile
//! Xing/Info counts with the actual stream. This does not decode the audio.
use serde_json::{json, Map, Value};
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};

const MAX_SIZE: u64 = 32 << 20;
const MAX_FRAMES: u64 = 65_536;
const MAX_TAG: usize = 256 << 10;
const TIME_BASE: u64 = 14_112_000;

fn number(data: &[u8], syncsafe: bool) -> Option<usize> {
    let bytes: [u8; 4] = data.get(..4)?.try_into().ok()?;
    if !syncsafe {
        return Some(u32::from_be_bytes(bytes) as usize);
    }
    bytes
        .into_iter()
        .try_fold(0, |n, b| (b < 128).then_some((n << 7) | b as usize))
}

fn text(frame: &[u8], version: u8) -> Option<String> {
    let (&encoding, data) = frame.split_first()?;
    let raw = match encoding {
        0 => data.iter().copied().map(char::from).collect(),
        3 if version == 4 => std::str::from_utf8(data).ok()?.to_owned(),
        1 | 2 if data.len() % 2 == 0 => {
            let (little, data) = match (encoding, data) {
                (1, [0xff, 0xfe, rest @ ..]) => (true, rest),
                (1, [0xfe, 0xff, rest @ ..]) => (false, rest),
                (2, bytes) if version == 4 => (false, bytes),
                _ => return None,
            };
            let words = data.as_chunks::<2>().0.iter().map(|pair| {
                let b = [pair[0], pair[1]];
                if little {
                    u16::from_le_bytes(b)
                } else {
                    u16::from_be_bytes(b)
                }
            });
            char::decode_utf16(words)
                .collect::<Result<String, _>>()
                .ok()?
        }
        _ => return None,
    };
    let value = raw.strip_suffix('\0').unwrap_or(&raw);
    (!value.is_empty() && !value.contains(['\u{feff}', '\u{fffd}'])).then(|| value.to_owned())
}

fn tags(
    mut data: &[u8],
    version: u8,
    pictures: &mut Vec<Value>,
    chapters: &mut Vec<Value>,
) -> Option<Map<String, Value>> {
    let mut result = Map::new();
    while !data.is_empty() && data[0] != 0 {
        let (header, rest) = data.split_at_checked(10)?;
        let len = number(&header[4..8], version == 4)?;
        if header[8..] != [0, 0] || len < 2 || (len > 16384 && &header[..4] != b"APIC") {
            return None;
        }
        let (frame, tail) = rest.split_at_checked(len)?;
        data = tail;
        match &header[..4] {
            b"APIC" => {
                if pictures.len() >= 8 || frame[0] > 3 {
                    return None;
                }
                let end = frame[1..].iter().position(|b| *b == 0)? + 1;
                let mime = &frame[1..end];
                let desc = frame.get(end + 2..)?;
                let bytes = if matches!(frame[0], 1 | 2) {
                    let at = desc
                        .as_chunks::<2>()
                        .0
                        .iter()
                        .position(|&pair| pair == [0, 0])?;
                    desc.get(at * 2 + 2..)?
                } else {
                    desc.get(desc.iter().position(|b| *b == 0)? + 1..)?
                };
                let codec = match mime {
                    b"image/jpeg"
                        if bytes.starts_with(&[0xff, 0xd8, 0xff])
                            && bytes.ends_with(&[0xff, 0xd9]) =>
                    {
                        "mjpeg"
                    }
                    b"image/png"
                        if bytes.starts_with(b"\x89PNG\r\n\x1a\n") && bytes.len() >= 33 =>
                    {
                        "png"
                    }
                    _ => return None,
                };
                pictures.push(json!({"index":1+pictures.len(),"codec_type":"video","codec_name":codec,"disposition":{"attached_pic":1}}));
                continue;
            }
            b"CHAP" => {
                if chapters.len() >= 1024 {
                    return None;
                }
                let fields = frame.get(frame.iter().position(|b| *b == 0)? + 1..)?;
                let start = number(fields, false)?;
                let end = number(fields.get(4..)?, false)?;
                if fields.len() < 16 || start >= end || end == u32::MAX as usize {
                    return None;
                }
                chapters
                    .push(json!({"start_time":start as f64/1000.0,"end_time":end as f64/1000.0}));
                continue;
            }
            _ => {}
        }
        let body = text(frame, version)?;
        let mut value = body.as_str();
        let key = match &header[..4] {
            b"TIT2" => "title",
            b"TPE1" => "artist",
            b"TPE2" => "album_artist",
            b"TALB" => "album",
            b"TCOM" => "composer",
            b"TCOP" => "copyright",
            b"TLAN" => "language",
            b"TRCK" => "track",
            b"TPOS" => "disc",
            b"TDRC" if version == 4 => "date",
            b"TYER" if version == 3 => "date",
            b"TSSE" => "encoder",
            b"TCON" if value.as_bytes().first()?.is_ascii_alphabetic() => "genre",
            b"TXXX" => {
                let (key, content) = value.split_once('\0')?;
                value = content;
                match key.to_ascii_lowercase().as_str() {
                    "comment" => "comment",
                    "narrator" => "narrator",
                    _ => return None,
                }
            }
            // Do not silently drop unknown tag conventions.
            _ => return None,
        };
        if value.is_empty() || value.contains('\0') || result.contains_key(key) {
            return None;
        }
        result.insert(key.into(), json!(value));
    }
    data.iter().all(|&b| b == 0).then_some(result)
}

#[derive(Clone, Copy)]
struct Frame {
    rate: u64,
    samples: u64,
    channels: u8,
    bitrate: u64,
    length: usize,
    side: usize,
}

/// Matroska laces carry one complete Layer III frame per packet.
pub(crate) fn packet_samples(data: &[u8], rate: u32, channels: u16) -> Option<usize> {
    let f = frame(data)?;
    (f.rate == u64::from(rate) && channels == u16::from(f.channels) && f.length == data.len())
        .then_some(f.samples as usize)
}

fn frame(header: &[u8]) -> Option<Frame> {
    let [a, b, c, d] = *header.first_chunk::<4>()?;
    // Eleven sync bits, Layer III and no optional CRC. Reserved version,
    // sample rate, emphasis and free-format bitrate all require deferral.
    if a != 0xff || b & 0xe7 != 0xe3 || d & 3 == 2 {
        return None;
    }
    let divisor = match (b >> 3) & 3 {
        3 => 1,
        2 => 2,
        0 => 4,
        _ => return None,
    };
    let rate = [44100_u64, 48000, 32000].get(((c >> 2) & 3) as usize)? / divisor;
    let index = usize::from(c >> 4).checked_sub(1)?;
    let kbps = if divisor == 1 {
        [
            32_u64, 40, 48, 56, 64, 80, 96, 112, 128, 160, 192, 224, 256, 320,
        ]
    } else {
        [
            8_u64, 16, 24, 32, 40, 48, 56, 64, 80, 96, 112, 128, 144, 160,
        ]
    };
    let bitrate = kbps.get(index)? * 1000;
    let samples = if divisor == 1 { 1152 } else { 576 };
    let length = (samples * bitrate / (8 * rate) + u64::from((c >> 1) & 1)) as usize;
    let channels = if d >> 6 == 3 { 1 } else { 2 };
    let side = match (divisor, channels) {
        (1, 2) => 32,
        (1, 1) | (_, 2) => 17,
        _ => 9,
    };
    (length > 4 + side && length <= 1441).then_some(Frame {
        rate,
        samples,
        channels,
        bitrate,
        length,
        side,
    })
}

struct Index {
    vbr: bool,
    count: u64,
    rate: u64,
    channels: u8,
}

fn index(data: &[u8], size: u64, frame: Frame) -> Option<Index> {
    let flags = number(data.get(4..)?, false)?;
    let count = number(data.get(8..)?, false)? as u64;
    if flags & 3 != 3
        || flags > 15
        || !(1..=MAX_FRAMES).contains(&count)
        || number(data.get(12..)?, false)? as u64 != size
    {
        return None;
    }
    let mut end = 16;
    if flags & 4 != 0 {
        end += 100;
        if !data.get(16..end)?.is_sorted() {
            return None;
        }
    }
    if flags & 8 != 0 {
        data.get(end..end + 4)?;
    }
    Some(Index {
        vbr: data.starts_with(b"Xing"),
        count,
        rate: frame.rate,
        channels: frame.channels,
    })
}

fn project(
    tags: Map<String, Value>,
    first: Frame,
    index: Option<Index>,
    count: u64,
    size: u64,
    len: u64,
) -> Option<Value> {
    let Frame {
        rate,
        samples,
        channels,
        bitrate,
        ..
    } = first;
    let (ticks, stream_rate) = if let Some(info) = index {
        if info.count != count || info.rate != rate || info.channels != channels {
            return None;
        }
        let samples = count * samples;
        let bits = if info.vbr {
            (size * 8 * rate + samples / 2) / samples
        } else {
            bitrate
        };
        (samples * (TIME_BASE / rate), bits)
    } else {
        // FFprobe estimates unindexed constant-rate duration from bytes,
        // including the occasional padding byte in MPEG audio frames.
        ((size * 8 * TIME_BASE + bitrate / 2) / bitrate, bitrate)
    };
    let micros = (ticks * 1_000_000 + TIME_BASE / 2) / TIME_BASE;
    if micros == 0 {
        return None;
    }
    // FFprobe formats stream time as ticks times its floating time base.
    // A half-microsecond can round differently in the integer format clock.
    let stream_seconds = ticks as f64 * (1.0 / TIME_BASE as f64);
    let duration = format!("{}.{:06}", micros / 1_000_000, micros % 1_000_000);
    let mut format = json!({"format_name":"mp3", "nb_streams":1, "duration":duration,
        "size":len.to_string(), "bit_rate":(len*8_000_000/micros).to_string()});
    if !tags.is_empty() {
        format["tags"] = Value::Object(tags);
    }
    Some(json!({"format":format, "streams":[{
        "index":0, "codec_type":"audio", "codec_name":"mp3", "channels":channels,
        "channel_layout":if channels==1 {"mono"} else {"stereo"}, "sample_rate":rate.to_string(),
        "bits_per_sample":0, "time_base":"1/14112000", "duration_ts":ticks,
        "duration":format!("{stream_seconds:.6}"), "bit_rate":stream_rate.to_string(),
        "disposition":{"default":0,"forced":0}
    }]}))
}

pub(super) fn metadata(file: &mut File, len: u64, head: &[u8]) -> io::Result<Option<Value>> {
    if !(128..=MAX_SIZE).contains(&len) {
        return Ok(None);
    }
    let mut start = 0;
    let mut metadata = Map::new();
    let mut pictures = Vec::new();
    let mut chapters = Vec::new();
    if head.starts_with(b"ID3") {
        if !matches!(head[3], 3 | 4) || head[4..6] != [0, 0] {
            return Ok(None);
        }
        let Some(size) = number(&head[6..10], true).filter(|&n| n <= MAX_TAG) else {
            return Ok(None);
        };
        start = 10 + size as u64;
        if start >= len {
            return Ok(None);
        }
        file.seek(SeekFrom::Start(10))?;
        let mut data = vec![0; size];
        file.read_exact(&mut data)?;
        let Some(parsed) = tags(&data, head[3], &mut pictures, &mut chapters) else {
            return Ok(None);
        };
        metadata = parsed;
    }
    file.seek(SeekFrom::End(-128))?;
    let mut marker = [0; 3];
    file.read_exact(&mut marker)?;
    let legacy = &marker == b"TAG";
    let end = if legacy { len - 128 } else { len };
    if end <= start || legacy && metadata.is_empty() {
        return Ok(None);
    }
    file.seek(SeekFrom::Start(start))?;
    let mut reader = BufReader::with_capacity(32 * 1024, file);
    let size = end - start;
    let mut left = size;
    let mut data = [0; 1441];
    let mut first: Option<Frame> = None;
    let mut info: Option<Index> = None;
    let mut count = 0;
    while left > 0 {
        if left < 4 || count == MAX_FRAMES {
            return Ok(None);
        }
        reader.read_exact(&mut data[..4])?;
        let Some(f) = frame(&data[..4]) else {
            return Ok(None);
        };
        if f.length as u64 > left {
            return Ok(None);
        }
        reader.read_exact(&mut data[4..f.length])?;
        let body = &data[..f.length];
        let payload = &body[4 + f.side..];
        if body.get(36..40) == Some(b"VBRI") {
            return Ok(None);
        }
        if payload.starts_with(b"Info") || payload.starts_with(b"Xing") {
            if left != size || body[4..4 + f.side].iter().any(|&b| b != 0) {
                return Ok(None);
            }
            let Some(header) = index(payload, size, f) else {
                return Ok(None);
            };
            info = Some(header);
        } else {
            if let Some(initial) = first {
                if initial.rate != f.rate
                    || initial.channels != f.channels
                    || (initial.bitrate != f.bitrate && !info.as_ref().is_some_and(|h| h.vbr))
                {
                    return Ok(None);
                }
            }
            first.get_or_insert(f);
            count += 1;
        }
        left -= f.length as u64;
    }
    let Some(first) = first else { return Ok(None) };
    if count < 3 || (legacy && info.is_none()) {
        return Ok(None);
    }
    let Some(mut report) = project(metadata, first, info, count, size, len) else {
        return Ok(None);
    };
    if let Some(streams) = report["streams"].as_array_mut() {
        streams.extend(pictures);
    }
    if !chapters.is_empty() {
        let mut last = 0.;
        let duration = report["format"]["duration"]
            .as_str()
            .and_then(|d| d.parse::<f64>().ok())
            .unwrap_or_default();
        for chapter in &chapters {
            if chapter["start_time"].as_f64().unwrap_or_default() < last {
                return Ok(None);
            }
            last = chapter["end_time"].as_f64().unwrap_or_default();
            if last > duration + 0.15 {
                return Ok(None);
            }
        }
        report["chapters"] = Value::Array(chapters);
    }
    Ok(Some(report))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mp3_refuses_discontinuities_embedded_payloads_and_excessive_lengths() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let inspect = |bytes: &[u8]| {
            std::fs::write(file.path(), bytes).unwrap();
            crate::probe(file.path()).unwrap()
        };
        // Six 128 kbit/s, 48 kHz Layer III frames. Metadata can be checked
        // independently of whether these synthetic packets decode as audio.
        let mut packet = [0; 384];
        packet[..4].copy_from_slice(&[0xff, 0xfb, 0x94, 0x00]);
        let mut bytes = packet.repeat(6);
        assert_eq!(inspect(&bytes).unwrap()["format"]["duration"], "0.144000");
        for replacement in [
            &b"ID3"[..],
            &[0xff, 0xfb, 0x94, 0xc0], // changed channel count
            &[0xff, 0xfb, 0x04, 0],    // free format
            &[0xff, 0xfb, 0x9c, 0],    // reserved rate
        ] {
            let mut damaged = bytes.clone();
            damaged[384..384 + replacement.len()].copy_from_slice(replacement);
            assert!(inspect(&damaged).is_none());
        }
        for marker in [b"VBRI", b"Xing", b"Info"] {
            bytes[36..40].copy_from_slice(marker);
            assert!(inspect(&bytes).is_none());
        }
        bytes[36..40].fill(0);
        let mut tagged = b"ID3\x04\0\0\0\0\0\x0cAPIC\0\0\0\x02\0\0\0A".to_vec();
        tagged.extend_from_slice(&bytes);
        assert!(inspect(&tagged).is_none());
        tagged[6..10].copy_from_slice(&[0x00, 0x10, 0x00, 0x01]);
        assert!(inspect(&tagged).is_none());
        file.as_file().set_len(MAX_SIZE + 1).unwrap();
        assert!(crate::probe(file.path()).unwrap().is_none());
    }
}
