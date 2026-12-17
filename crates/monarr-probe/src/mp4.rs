//! Bound both traversal and allocation even when moov follows a huge mdat.
use serde_json::{json, Value};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

mod m4a;
pub(super) use m4a::audio_metadata;

const MAX_MOOV: u64 = 2 * 1024 * 1024;
type Atom<'a> = ([u8; 4], &'a [u8]);

fn u32_at(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

fn header(bytes: &[u8], remaining: u64) -> Option<([u8; 4], usize, u64)> {
    let name = bytes.get(4..8)?.try_into().ok()?;
    let (prefix, size) = match u32_at(bytes, 0)? {
        0 => (8, remaining),
        1 => (16, u64::from_be_bytes(bytes.get(8..16)?.try_into().ok()?)),
        n => (8, u64::from(n)),
    };
    (size >= prefix as u64 && size <= remaining).then_some((name, prefix, size))
}

fn atoms(mut bytes: &[u8]) -> Option<Vec<Atom<'_>>> {
    let mut result = Vec::new();
    while !bytes.is_empty() {
        if result.len() >= 256 {
            return None;
        }
        let (name, prefix, len) = header(bytes, bytes.len() as u64)?;
        let (atom, rest) = bytes.split_at_checked(len as usize)?;
        result.push((name, &atom[prefix..]));
        bytes = rest;
    }
    Some(result)
}

fn single<'a>(atoms: &[Atom<'a>], name: &[u8; 4]) -> Option<&'a [u8]> {
    let mut hits = atoms.iter().filter(|(key, _)| key == name);
    let (_, payload) = hits.next()?;
    hits.next().is_none().then_some(*payload)
}

fn duration(movie: &[u8]) -> Option<f64> {
    let (scale, ticks) = match movie.first()? {
        0 => (u32_at(movie, 12)?, u64::from(u32_at(movie, 16)?)),
        1 => (
            u32_at(movie, 20)?,
            u64::from_be_bytes(movie.get(24..32)?.try_into().ok()?),
        ),
        _ => return None,
    };
    if scale == 0 || ticks == 0 || ticks == u64::MAX || ticks == u64::from(u32::MAX) {
        return None;
    }
    Some(ticks as f64 / f64::from(scale))
}

fn descriptor(bytes: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
    if *bytes.first()? != tag {
        return None;
    }
    let mut size = 0_usize;
    for i in 1..=4 {
        let b = bytes.get(i)?;
        size = size * 128 + (b & 127) as usize;
        if b & 128 == 0 {
            return bytes.get(i + 1..)?.split_at_checked(size);
        }
    }
    None
}

// Sample entry channel counts can be placeholders. For AAC-LC, use the
// AudioSpecificConfig inside esds and decline explicit or extended layouts.
fn aac(entry: &[u8], strict: bool) -> Option<(u32, u8)> {
    let esds = single(&atoms(entry.get(28..)?)?, b"esds")?;
    let (es, trailing) = descriptor(esds.get(4..)?, 3)?;
    if es.get(2)? & 0xe0 != 0 {
        return None;
    }
    let (decoder, sl) = descriptor(es.get(3..)?, 4)?;
    if *decoder.first()? != 0x40 {
        return None;
    }
    let (config, extensions) = descriptor(decoder.get(13..)?, 5)?;
    let bits = u16::from_be_bytes(config.get(..2)?.try_into().ok()?);
    // Reject unsupported frame lengths, SBR/PS, non-audio descriptors,
    // extra streams and unconsumed decoder extensions in the strict path.
    if strict
        && (u32_at(esds, 0)? != 0
            || !trailing.is_empty()
            || descriptor(sl, 6)? != (&[2][..], &[][..])
            || decoder[1] != 0x15
            || !extensions.is_empty()
            || bits & 7 != 0
            || !matches!(&config[2..], [] | [0x56, 0xe5, 0]))
    {
        return None;
    }
    if bits >> 11 != 2 {
        return None;
    }
    let rates = [
        96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
    ];
    let rate = *rates.get(((bits >> 7) & 15) as usize)?;
    let channels = match ((bits >> 3) & 15) as u8 {
        n @ 1..=6 => n,
        7 => 8,
        _ => return None,
    };
    Some((rate, channels))
}

fn stream(track: &[u8], index: usize) -> Option<Value> {
    let media = atoms(single(&atoms(track)?, b"mdia")?)?;
    let handler = single(&media, b"hdlr")?.get(8..12)?;
    let minf = atoms(single(&media, b"minf")?)?;
    let stbl = atoms(single(&minf, b"stbl")?)?;
    let stsd = single(&stbl, b"stsd")?;
    if u32_at(stsd, 4)? != 1 {
        return None;
    }
    let entries = atoms(stsd.get(8..)?)?;
    let [(id, entry)] = entries.as_slice() else {
        return None;
    };
    let mut projection = match handler {
        b"vide" => {
            let codec = match id {
                b"avc1" | b"avc3" => "h264",
                b"hev1" | b"hvc1" => "hevc",
                b"av01" => "av1",
                b"vp09" => "vp9",
                b"mp4v" => "mpeg4",
                _ => return None,
            };
            let wh = u32_at(entry, 24)?;
            if entry.len() < 78 || wh >> 16 == 0 || wh & 0xffff == 0 {
                return None;
            }
            json!({"codec_type": "video", "codec_name": codec, "width": wh >> 16, "height": wh & 0xffff})
        }
        b"soun" if id == b"mp4a" => {
            let (rate, channels) = aac(entry, false)?;
            json!({"codec_type": "audio", "codec_name": "aac", "channels": channels, "sample_rate": rate.to_string()})
        }
        b"soun" => {
            let codec = match id {
                b"ac-3" => "ac3",
                b"ec-3" => "eac3",
                b"Opus" => "opus",
                b"fLaC" => "flac",
                b"alac" => "alac",
                _ => return None,
            };
            json!({"codec_type": "audio", "codec_name": codec})
        }
        b"sbtl" | b"text" if id == b"tx3g" => {
            json!({"codec_type": "subtitle", "codec_name": "mov_text"})
        }
        _ => return None,
    };
    projection["index"] = json!(index);
    if let Some(mdhd) = single(&media, b"mdhd") {
        let at = match mdhd.first()? {
            0 => 20,
            1 => 32,
            _ => return None,
        };
        let code = u16::from_be_bytes(mdhd.get(at..at + 2)?.try_into().ok()?);
        let lang = [10, 5, 0].map(|shift| (((code >> shift) & 31_u16) as u8) + 96);
        if lang.iter().all(u8::is_ascii_lowercase) {
            projection["tags"]["language"] = json!(std::str::from_utf8(&lang).ok()?);
        }
    }
    Some(projection)
}

pub(super) fn metadata(file: &mut File, file_len: u64) -> Option<Value> {
    let mut pos = 0_u64;
    for _ in 0..64 {
        let remaining = file_len.checked_sub(pos)?;
        let mut bytes = [0; 16];
        file.seek(SeekFrom::Start(pos)).ok()?;
        let size = remaining.min(16) as usize;
        file.read_exact(&mut bytes[..size]).ok()?;
        let (name, prefix, size) = header(&bytes[..size], remaining)?;
        if &name == b"moov" {
            if size > MAX_MOOV {
                return None;
            }
            let mut moov = vec![0; size as usize - prefix];
            file.seek(SeekFrom::Start(pos + prefix as u64)).ok()?;
            file.read_exact(&mut moov).ok()?;
            let children = atoms(&moov)?;
            let mut result = json!({"format": { "format_name": "mov,mp4,m4a,3gp,3g2,mj2" }});
            if let Some(seconds) = single(&children, b"mvhd").and_then(duration) {
                result["format"]["duration"] = json!(format!("{seconds:.6}"));
            }
            let mut streams = Vec::new();
            for (tag, body) in children {
                if &tag == b"trak" {
                    if streams.len() >= 64 {
                        return None;
                    }
                    streams.push(stream(body, streams.len())?);
                }
            }
            if streams.is_empty() {
                return None;
            }
            result["streams"] = Value::Array(streams);
            return Some(result);
        }
        pos += size;
    }
    None
}
