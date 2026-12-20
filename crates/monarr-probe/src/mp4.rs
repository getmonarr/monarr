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

fn acmod_channels(acmod: u8, lfeon: u8) -> Option<u8> {
    let base = match acmod {
        0 => 2, // 1+1 dual mono
        1 => 1, // 1/0 C
        2 => 2, // 2/0 L, R
        3 => 3, // 3/0 L, C, R
        4 => 3, // 2/1 L, R, S
        5 => 4, // 3/1 L, C, R, S
        6 => 4, // 2/2 L, R, SL, SR
        7 => 5, // 3/2 L, C, R, SL, SR
        _ => return None,
    };
    Some(base + u8::from(lfeon != 0))
}

fn sample_entry_child_atoms(entry: &[u8]) -> Option<Vec<Atom<'_>>> {
    let version = u16::from_be_bytes(entry.get(8..10)?.try_into().ok()?);
    let offset = match version {
        0 => 28,
        1 => 44,
        2 => 64,
        _ => return None,
    };
    atoms(entry.get(offset..)?)
}

fn sample_entry_channels(entry: &[u8]) -> Option<u8> {
    let ch = u16::from_be_bytes(entry.get(16..18)?.try_into().ok()?);
    (1..=64).contains(&ch).then_some(ch as u8)
}

fn non_aac_audio_channels(id: &[u8; 4], entry: &[u8]) -> Option<u8> {
    let children = sample_entry_child_atoms(entry);
    let from_box = children.as_deref().and_then(|boxes| match id {
        b"ac-3" => {
            let dac3 = single(boxes, b"dac3")?;
            let b1 = *dac3.get(1)?;
            acmod_channels((b1 >> 3) & 0x07, (b1 >> 2) & 0x01)
        }
        b"ec-3" => {
            let dec3 = single(boxes, b"dec3")?;
            if dec3.len() < 5 {
                return None;
            }
            let num_ind_sub = dec3[1] & 0x07;
            // Parse independent substream 0 (primary program); avoid double-counting dependent
            // substreams unless we know their exact chan_loc contribution.
            let b1 = dec3[3];
            let base = acmod_channels((b1 >> 1) & 0x07, b1 & 0x01)?;
            let num_dep_sub = (dec3[4] >> 1) & 0x0f;
            if num_ind_sub == 0 && num_dep_sub == 0 {
                Some(base)
            } else if num_dep_sub > 0 && dec3.len() >= 6 {
                // ETSI TS 102 366 F.6.1 chan_loc (9 bits): 5 channel pairs + 4 single channels.
                let chan_loc = (u16::from(dec3[4] & 0x01) << 8) | u16::from(dec3[5]);
                let weights = [2u8, 2, 1, 1, 2, 2, 2, 1, 1];
                let mut extra = 0u8;
                for (bit, &w) in weights.iter().enumerate() {
                    if (chan_loc >> (8 - bit)) & 1 != 0 {
                        extra = extra.saturating_add(w);
                    }
                }
                let total = base.saturating_add(extra);
                (1..=64).contains(&total).then_some(total)
            } else {
                sample_entry_channels(entry).or(Some(base))
            }
        }
        b"Opus" => {
            let dops = single(boxes, b"dOps")?;
            let ch = *dops.get(1)?;
            (1..=64).contains(&ch).then_some(ch)
        }
        b"fLaC" => {
            let dfla = single(boxes, b"dfLa")?;
            if dfla.len() < 26 || (dfla[4] & 0x7f) != 0 {
                return None;
            }
            let packed = u64::from_be_bytes(dfla.get(18..26)?.try_into().ok()?);
            Some((((packed >> 41) & 7) as u8) + 1)
        }
        b"alac" => {
            let alac = single(boxes, b"alac")?;
            let ch = *alac.get(13)?;
            (1..=64).contains(&ch).then_some(ch)
        }
        _ => None,
    });
    from_box.or_else(|| sample_entry_channels(entry))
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
            let mut obj = json!({"codec_type": "audio", "codec_name": codec});
            if let Some(channels) = non_aac_audio_channels(id, entry) {
                obj["channels"] = json!(channels);
            }
            obj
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

#[cfg(test)]
mod tests {
    use super::*;

    fn atom(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let len = (8 + payload.len()) as u32;
        let mut out = Vec::with_capacity(len as usize);
        out.extend_from_slice(&len.to_be_bytes());
        out.extend_from_slice(tag);
        out.extend_from_slice(payload);
        out
    }

    fn audio_sample_entry(codec: &[u8; 4], channels_field: u16, extra: &[u8]) -> Vec<u8> {
        let mut payload = vec![0u8; 28];
        payload[16..18].copy_from_slice(&channels_field.to_be_bytes());
        payload.extend_from_slice(extra);
        atom(codec, &payload)
    }

    fn track_with_audio_entry(entry: Vec<u8>) -> Vec<u8> {
        let mut stsd_payload = vec![0u8; 8];
        stsd_payload[4..8].copy_from_slice(&1u32.to_be_bytes());
        stsd_payload.extend_from_slice(&entry);
        let stbl = atom(b"stbl", &atom(b"stsd", &stsd_payload));
        let minf = atom(b"minf", &stbl);
        let mut hdlr_payload = vec![0u8; 12];
        hdlr_payload[8..12].copy_from_slice(b"soun");
        let mut mdia_payload = atom(b"hdlr", &hdlr_payload);
        mdia_payload.extend_from_slice(&minf);
        atom(b"mdia", &mdia_payload)
    }

    #[test]
    fn msv08_non_aac_mp4_audio_populates_channels() {
        // AC-3 5.1: acmod=7 (111), lfeon=1 => b1 = (7 << 3) | (1 << 2) = 0x3c.
        let dac3 = atom(b"dac3", &[0x08, 0x3c, 0x00]);
        let ac3_trak = track_with_audio_entry(audio_sample_entry(b"ac-3", 2, &dac3));
        let ac3 = stream(&ac3_trak, 0).unwrap();
        assert_eq!(ac3["codec_name"], "ac3");
        assert_eq!(ac3["channels"], 6);

        // E-AC-3 5.1 (no dep sub): dec3[3] = (acmod=7 << 1) | lfeon=1 = 0x0f.
        let dec3 = atom(b"dec3", &[0x00, 0x00, 0x00, 0x0f, 0x00]);
        let eac3_trak = track_with_audio_entry(audio_sample_entry(b"ec-3", 2, &dec3));
        let eac3 = stream(&eac3_trak, 0).unwrap();
        assert_eq!(eac3["codec_name"], "eac3");
        assert_eq!(eac3["channels"], 6);

        // Opus 2ch via dOps.
        let dops = atom(b"dOps", &[0, 2, 0x01, 0x38, 0, 0, 0xbb, 0x80]);
        let opus_trak = track_with_audio_entry(audio_sample_entry(b"Opus", 2, &dops));
        let opus = stream(&opus_trak, 0).unwrap();
        assert_eq!(opus["codec_name"], "opus");
        assert_eq!(opus["channels"], 2);

        // FLAC 6ch via dfLa (STREAMINFO packed at offset 18..26: channels-1 = 5).
        let mut dfla_payload = vec![0u8; 42];
        dfla_payload[4] = 0x80; // STREAMINFO block type 0
        let packed: u64 = (48_000u64 << 44) | (5u64 << 41) | (23u64 << 36);
        dfla_payload[18..26].copy_from_slice(&packed.to_be_bytes());
        let dfla = atom(b"dfLa", &dfla_payload);
        let flac_trak = track_with_audio_entry(audio_sample_entry(b"fLaC", 2, &dfla));
        let flac = stream(&flac_trak, 0).unwrap();
        assert_eq!(flac["codec_name"], "flac");
        assert_eq!(flac["channels"], 6);

        // ALAC 2ch via alac specific config (byte 13).
        let mut alac_payload = vec![0u8; 28];
        alac_payload[13] = 2;
        let alac_box = atom(b"alac", &alac_payload);
        let alac_trak = track_with_audio_entry(audio_sample_entry(b"alac", 1, &alac_box));
        let alac = stream(&alac_trak, 0).unwrap();
        assert_eq!(alac["codec_name"], "alac");
        assert_eq!(alac["channels"], 2);
    }
}
