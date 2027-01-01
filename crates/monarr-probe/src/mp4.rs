//! Bound both traversal and allocation even when moov follows a huge mdat.
use serde_json::{json, Value};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};

mod m4a;
pub(super) use m4a::audio_metadata;

const MAX_MOOV: u64 = 16 * 1024 * 1024;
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

/// Check finite movie and data box lengths in an ISO file with a file type
/// box. Skip media payloads and decline open-ended or malformed layouts.
pub fn mp4_declared_truncation(file: &mut File) -> bool {
    let Ok(meta) = file.metadata() else {
        return false;
    };
    let mut pos = 0;
    for _ in 0..64 {
        let remaining = meta.len() - pos;
        let mut bytes = [0; 16];
        let head = &mut bytes[..remaining.min(16) as usize];
        if file.seek(SeekFrom::Start(pos)).is_err() || file.read_exact(head).is_err() {
            return false;
        }
        // Pass a separate bound so the parser returns the declared size even
        // when larger than the disk file. A zero size extends to EOF.
        let Some((name, prefix, size)) = header(head, u64::MAX) else {
            return false;
        };
        if size == u64::MAX || (pos == 0 && (&name != b"ftyp" || size < prefix as u64 + 8)) {
            return false;
        }
        if size > remaining {
            return matches!(&name, b"mdat" | b"moov");
        }
        pos += size;
    }
    false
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

pub(crate) fn descriptor(bytes: &[u8], tag: u8) -> Option<(&[u8], &[u8])> {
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
pub(crate) fn aac(entry: &[u8], strict: bool) -> Option<(u32, u8)> {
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

enum TrackParse {
    Stream(Value),
    Skip,
    Malformed,
}

#[cfg(test)]
impl TrackParse {
    fn unwrap(self) -> Value {
        match self {
            Self::Stream(v) => v,
            _ => panic!("expected TrackParse::Stream"),
        }
    }
}

fn stream(track: &[u8], index: usize) -> TrackParse {
    let Some(track_atoms) = atoms(track) else {
        return TrackParse::Malformed;
    };
    let Some(media) = single(&track_atoms, b"mdia").and_then(atoms) else {
        return TrackParse::Malformed;
    };
    let Some(handler) = single(&media, b"hdlr").and_then(|h| h.get(8..12)) else {
        return TrackParse::Malformed;
    };
    let Some(minf) = single(&media, b"minf").and_then(atoms) else {
        return TrackParse::Malformed;
    };
    let Some(stbl) = single(&minf, b"stbl").and_then(atoms) else {
        return TrackParse::Malformed;
    };
    let Some(stsd) = single(&stbl, b"stsd") else {
        return TrackParse::Malformed;
    };
    let Some(entry_count) = u32_at(stsd, 4) else {
        return TrackParse::Malformed;
    };
    if entry_count != 1 {
        return if matches!(handler, b"vide" | b"soun") {
            TrackParse::Malformed
        } else {
            TrackParse::Skip
        };
    }
    let Some(entries) = stsd.get(8..).and_then(atoms) else {
        return TrackParse::Malformed;
    };
    let [(id, entry)] = entries.as_slice() else {
        return if matches!(handler, b"vide" | b"soun") {
            TrackParse::Malformed
        } else {
            TrackParse::Skip
        };
    };
    let mut projection = match handler {
        b"vide" => {
            let codec = match id {
                b"avc1" | b"avc3" => "h264",
                b"hev1" | b"hvc1" | b"dvhe" | b"dvh1" => "hevc",
                b"av01" => "av1",
                b"vp09" => "vp9",
                b"mp4v" => "mpeg4",
                _ => return TrackParse::Skip,
            };
            let Some(wh) = u32_at(entry, 24) else {
                return TrackParse::Malformed;
            };
            if entry.len() < 78 || wh >> 16 == 0 || wh & 0xffff == 0 {
                return TrackParse::Malformed;
            }
            let mut video = json!({"codec_type": "video", "codec_name": codec, "width": wh >> 16, "height": wh & 0xffff});
            let Some(child_atoms) = entry.get(78..).and_then(atoms) else {
                return TrackParse::Malformed;
            };
            for (name, data) in child_atoms {
                match &name {
                    b"colr" if matches!(data.get(..4), Some(b"nclc" | b"nclx")) => {
                        for (key, offset) in [
                            ("color_primaries", 4),
                            ("color_transfer", 6),
                            ("color_space", 8),
                        ] {
                            let Some(raw_bytes) = data.get(offset..offset + 2) else {
                                return TrackParse::Malformed;
                            };
                            let Ok(pair) = raw_bytes.try_into() else {
                                return TrackParse::Malformed;
                            };
                            super::color_field(&mut video, key, u16::from_be_bytes(pair) as u64);
                        }
                    }
                    b"hvcC" if data.len() >= 19 => {
                        video["bits_per_raw_sample"] = json!((8 + (data[17] & 7)).to_string());
                    }
                    b"dvcC" | b"dvvC" => {
                        video["side_data_list"] =
                            json!([{"side_data_type":"DOVI configuration record"}])
                    }
                    _ => {}
                }
            }
            video
        }
        // Remuxing a chaptered M4B can retain a timed metadata track in
        // addition to its QuickTime text track and Nero chapter list.
        // Count it in the inventory without treating it as playable audio.
        b"meta" if id == b"gpmd" && entry.len() >= 8 => {
            json!({"codec_type":"data","codec_name":"bin_data"})
        }
        b"text" if id == b"text" => json!({"codec_type":"data","codec_name":"bin_data"}),
        b"soun" if id == b"mp4a" => {
            let Some((rate, channels)) = aac(entry, false) else {
                return TrackParse::Malformed;
            };
            json!({"codec_type": "audio", "codec_name": "aac", "channels": channels, "sample_rate": rate.to_string()})
        }
        b"soun" => {
            let codec = match id {
                b"ac-3" => "ac3",
                b"ec-3" => "eac3",
                b"dtsc" | b"dtsh" | b"dtsl" | b"dtse" => "dts",
                b"Opus" => "opus",
                b"fLaC" => "flac",
                b"alac" => "alac",
                _ => return TrackParse::Skip,
            };
            let mut obj = json!({"codec_type": "audio", "codec_name": codec});
            if codec == "opus" {
                obj["sample_rate"] = json!("48000");
            } else if matches!(codec, "ac3" | "eac3") {
                if let Some(boxes) = sample_entry_child_atoms(entry) {
                    let code = if codec == "ac3" {
                        single(&boxes, b"dac3").and_then(|b| b.first())
                    } else {
                        single(&boxes, b"dec3").and_then(|b| b.get(2))
                    };
                    if let Some(rate) =
                        code.and_then(|v| [48000, 44100, 32000].get(usize::from(v >> 6)))
                    {
                        obj["sample_rate"] = json!(rate.to_string());
                    }
                }
            }
            if let Some(channels) = non_aac_audio_channels(id, entry) {
                obj["channels"] = json!(channels);
            }
            obj
        }
        b"sbtl" | b"text" if id == b"tx3g" => {
            json!({"codec_type": "subtitle", "codec_name": "mov_text"})
        }
        _ => return TrackParse::Skip,
    };
    projection["index"] = json!(index);
    if let Some(mdhd) = single(&media, b"mdhd") {
        if let Some(seconds) = duration(mdhd) {
            projection["duration"] = json!(format!("{seconds:.6}"));
            if let Some(stsz) = single(&stbl, b"stsz") {
                let Some(size) = u32_at(stsz, 4) else {
                    return TrackParse::Malformed;
                };
                let Some(count) = u32_at(stsz, 8).map(u64::from) else {
                    return TrackParse::Malformed;
                };
                let bytes = if size == 0 {
                    if stsz.len() as u64 != 12 + 4 * count {
                        return TrackParse::Malformed;
                    }
                    stsz[12..]
                        .as_chunks::<4>()
                        .0
                        .iter()
                        .map(|&n| u64::from(u32::from_be_bytes(n)))
                        .sum()
                } else {
                    count * size as u64
                };
                if count > 0 {
                    projection["nb_frames"] = json!(count.to_string());
                    projection["bit_rate"] =
                        json!(((bytes as f64 * 8.0 / seconds) as u64).to_string());
                    if handler == b"vide" {
                        let Some(scale) = u32_at(mdhd, if mdhd[0] == 1 { 20 } else { 12 }) else {
                            return TrackParse::Malformed;
                        };
                        let ticks = (seconds * scale as f64).round() as u64;
                        projection["avg_frame_rate"] =
                            json!(format!("{}/{}", count * scale as u64, ticks));
                    }
                }
            }
        }
    }
    if let Some(mdhd) = single(&media, b"mdhd") {
        let Some(ver) = mdhd.first() else {
            return TrackParse::Malformed;
        };
        let at = match ver {
            0 => 20,
            1 => 32,
            _ => return TrackParse::Malformed,
        };
        let Some(raw_lang) = mdhd.get(at..at + 2) else {
            return TrackParse::Malformed;
        };
        let Ok(pair) = raw_lang.try_into() else {
            return TrackParse::Malformed;
        };
        let code = u16::from_be_bytes(pair);
        let lang = [10, 5, 0].map(|shift| (((code >> shift) & 31_u16) as u8) + 96);
        if lang.iter().all(u8::is_ascii_lowercase) {
            if let Ok(lang_str) = std::str::from_utf8(&lang) {
                projection["tags"]["language"] = json!(lang_str);
            }
        }
    }
    TrackParse::Stream(projection)
}

// Nero chapter lists store start times in units of 100 ns. Keep the
// original bounds for the audiobook decoder to check against actual PCM.
fn movie_tags(children: &[Atom<'_>], report: &mut Value) -> Option<()> {
    for (_, user) in children.iter().filter(|(tag, _)| tag == b"udta") {
        for (tag, bytes) in atoms(user)? {
            if &tag == b"chpl" {
                if report.get("chapters").is_some() {
                    return None;
                }
                let mut body = match bytes.first()? {
                    0 => bytes.get(4..)?,
                    1 => bytes.get(8..)?,
                    _ => return None,
                };
                let count = *body.first()?;
                body = &body[1..];
                let mut starts = Vec::new();
                for _ in 0..count {
                    let start =
                        u64::from_be_bytes(body.get(..8)?.try_into().ok()?) as f64 / 10_000_000.;
                    body = body.get(9 + usize::from(*body.get(8)?)..)?;
                    starts.push(start);
                }
                if !body.is_empty() {
                    return None;
                }
                let duration = report["format"]["duration"].as_str()?.parse::<f64>().ok()?;
                let mut chapters = Vec::new();
                for (i, start) in starts.iter().enumerate() {
                    let end = starts.get(i + 1).copied().unwrap_or(duration);
                    if *start >= end {
                        return None;
                    }
                    chapters.push(json!({"start_time": start, "end_time": end}));
                }
                report["chapters"] = Value::Array(chapters);
            } else if &tag == b"meta" {
                let fields = atoms(bytes.get(4..)?)?;
                let Some(list) = single(&fields, b"ilst") else {
                    continue;
                };
                for (name, entry) in atoms(list)? {
                    let key = match &name {
                        b"trkn" => "track",
                        b"disk" => "disc",
                        b"\xa9nam" => "title",
                        b"\xa9ART" => "artist",
                        b"\xa9alb" => "album",
                        b"\xa9wrt" => "composer",
                        b"\xa9nrt" => "©nrt",
                        b"----" => {
                            let children = atoms(entry)?;
                            let owner = single(&children, b"mean")?.get(4..)?;
                            let name = single(&children, b"name")?.get(4..)?;
                            if !owner.eq_ignore_ascii_case(b"com.apple.iTunes")
                                || !name.eq_ignore_ascii_case(b"narrator")
                            {
                                continue;
                            }
                            "----:com.apple.itunes:narrator"
                        }
                        b"aART" => "album_artist",
                        _ => continue,
                    };
                    let item = single(&atoms(entry)?, b"data")?;
                    if matches!(key, "©nrt" | "----:com.apple.itunes:narrator")
                        && u32_at(item, 0)? != 1
                    {
                        return None;
                    }
                    let data = item.get(8..)?;
                    if report["format"]["tags"].get(key).is_some() {
                        return None;
                    }
                    let value = if matches!(key, "track" | "disc") {
                        let n = u16::from_be_bytes(data.get(2..4)?.try_into().ok()?);
                        let total = u16::from_be_bytes(data.get(4..6)?.try_into().ok()?);
                        if total == 0 {
                            n.to_string()
                        } else {
                            format!("{n}/{total}")
                        }
                    } else {
                        if data.len() > 16384 {
                            return None;
                        }
                        std::str::from_utf8(data).ok()?.to_owned()
                    };
                    report["format"]["tags"][key] = Value::String(value);
                }
            }
        }
    }
    Some(())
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
            movie_tags(&children, &mut result)?;
            let mut streams = Vec::new();
            let mut track_idx = 0usize;
            let mut skipped_any = false;
            for (tag, body) in children {
                if &tag == b"trak" {
                    if track_idx >= 64 {
                        return None;
                    }
                    match stream(body, track_idx) {
                        TrackParse::Stream(s) => streams.push(s),
                        TrackParse::Skip => skipped_any = true,
                        TrackParse::Malformed => return None,
                    }
                    track_idx += 1;
                }
            }
            if streams.is_empty()
                || (skipped_any
                    && !streams
                        .iter()
                        .any(|s| matches!(s["codec_type"].as_str(), Some("video" | "audio"))))
            {
                return None;
            }
            result["streams"] = Value::Array(streams);
            return Some(result);
        }
        pos += size;
    }
    None
}

// A readable moov alone is insufficient. Walk all top-level boxes, skipping
// payloads by their declared sizes and rejecting ambiguous movie inventories.
pub(super) fn inventory(file: &mut File, len: u64) -> bool {
    let mut pos = 0;
    let mut movie = false;
    let mut media = false;
    for _ in 0..4096 {
        if pos == len {
            return movie && media;
        }
        let mut bytes = [0; 16];
        let n = (len - pos).min(16) as usize;
        if file.seek(SeekFrom::Start(pos)).is_err() || file.read_exact(&mut bytes[..n]).is_err() {
            return false;
        }
        let Some((name, prefix, size)) = header(&bytes[..n], len - pos) else {
            return false;
        };
        match &name {
            b"moov" if movie => return false,
            b"moov" => movie = true,
            b"mdat" if size > prefix as u64 => media = true,
            _ => {}
        }
        pos += size;
    }
    false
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

    #[test]
    fn native_audiobook_reads_only_explicit_narrator_tags() {
        let data = atom(b"data", b"\0\0\0\x01\0\0\0\0Test Reader");
        let mut free = atom(b"mean", b"\0\0\0\0com.apple.iTunes");
        free.extend(atom(b"name", b"\0\0\0\0NARRATOR"));
        free.extend_from_slice(&data);
        let mut fields = atom(b"----", &free);
        fields.extend(atom(b"\xa9nrt", &data));
        let mut meta = vec![0; 4];
        meta.extend(atom(b"ilst", &fields));
        let user = atom(b"meta", &meta);
        let mut report = json!({"format":{}});
        movie_tags(&[(*b"udta", &user)], &mut report).unwrap();
        let tags = &report["format"]["tags"];
        assert_eq!(tags["----:com.apple.itunes:narrator"], "Test Reader");
        assert_eq!(tags["©nrt"], "Test Reader");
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

    #[tokio::test]
    async fn native_mp4_requires_complete_boxes_and_unique_movie() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let ac3 = audio_sample_entry(b"ac-3", 2, &atom(b"dac3", &[8, 0x3c, 0]));
        let movie = atom(b"moov", &atom(b"trak", &track_with_audio_entry(ac3)));
        let mut bytes = atom(b"ftyp", b"mp42");
        bytes.extend_from_slice(&movie);
        bytes.extend_from_slice(&atom(b"mdat", &[1, 2, 3]));
        let inspect = || {
            crate::ffprobe(
                std::path::Path::new("/missing"),
                file.path(),
                crate::Profile::Integrity,
            )
        };
        std::fs::write(file.path(), &bytes).unwrap();
        let report: Value = serde_json::from_slice(&inspect().await.unwrap().stdout).unwrap();
        assert_eq!(report["streams"][0]["channels"], 6);
        std::fs::write(file.path(), &bytes[..bytes.len() - 1]).unwrap();
        assert!(inspect().await.is_err());
        bytes.extend_from_slice(&movie);
        std::fs::write(file.path(), bytes).unwrap();
        assert!(inspect().await.is_err());
    }

    #[test]
    fn msv08_non_aac_mp4_audio_populates_channels() {
        // AC-3 5.1: acmod=7 (111), lfeon=1 => b1 = (7 << 3) | (1 << 2) = 0x3c.
        let dac3 = atom(b"dac3", &[0x08, 0x3c, 0x00]);
        let ac3_trak = track_with_audio_entry(audio_sample_entry(b"ac-3", 2, &dac3));
        let ac3 = stream(&ac3_trak, 0).unwrap();
        assert_eq!(ac3["codec_name"], "ac3");
        assert_eq!(ac3["channels"], 6);
        assert_eq!(ac3["sample_rate"], "48000");

        // E-AC-3 5.1 (no dep sub): dec3[3] = (acmod=7 << 1) | lfeon=1 = 0x0f.
        let dec3 = atom(b"dec3", &[0x00, 0x00, 0x00, 0x0f, 0x00]);
        let eac3_trak = track_with_audio_entry(audio_sample_entry(b"ec-3", 2, &dec3));
        let eac3 = stream(&eac3_trak, 0).unwrap();
        assert_eq!(eac3["codec_name"], "eac3");
        assert_eq!(eac3["channels"], 6);
        assert_eq!(eac3["sample_rate"], "48000");

        // Opus 2ch via dOps.
        let dops = atom(b"dOps", &[0, 2, 0x01, 0x38, 0, 0, 0x3e, 0x80, 0, 0, 0]);
        let opus_trak = track_with_audio_entry(audio_sample_entry(b"Opus", 2, &dops));
        let opus = stream(&opus_trak, 0).unwrap();
        assert_eq!(opus["codec_name"], "opus");
        assert_eq!(opus["channels"], 2);
        assert_eq!(opus["sample_rate"], "48000");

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

/// Return the one audio mdhd language field in an ordinary, unambiguous MP4.
/// Extended tags and fragmented movies need the remux compatibility path.
pub(super) fn audio_language_offset(file: &mut File, len: u64) -> Option<u64> {
    let mut pos = 0;
    let mut language = None;
    let mut movie = false;
    let mut media = false;
    for _ in 0..4096 {
        if pos == len {
            return language.filter(|_| media);
        }
        let remaining = len.checked_sub(pos)?;
        file.seek(SeekFrom::Start(pos)).ok()?;
        let mut bytes = [0; 16];
        let n = remaining.min(16) as usize;
        file.read_exact(&mut bytes[..n]).ok()?;
        let (name, prefix, size) = header(&bytes[..n], remaining)?;
        match &name {
            b"moof" => return None,
            b"mdat" if size > prefix as u64 => media = true,
            b"moov" => {
                if movie || size > MAX_MOOV {
                    return None;
                }
                movie = true;
                let base = pos + prefix as u64;
                file.seek(SeekFrom::Start(base)).ok()?;
                let mut moov = vec![0; size as usize - prefix];
                file.read_exact(&mut moov).ok()?;
                for (kind, track) in atoms(&moov)? {
                    if &kind == b"mvex" {
                        return None;
                    }
                    if &kind != b"trak" {
                        continue;
                    }
                    let mdia = atoms(single(&atoms(track)?, b"mdia")?)?;
                    if single(&mdia, b"hdlr")?.get(8..12)? != b"soun" {
                        continue;
                    }
                    if language.is_some() || mdia.iter().any(|(tag, _)| tag == b"elng") {
                        return None;
                    }
                    let mdhd = single(&mdia, b"mdhd")?;
                    let at = match (u32_at(mdhd, 0)?, mdhd.len()) {
                        (0, 24) => 20,
                        (0x01000000, 36) => 32,
                        _ => return None,
                    };
                    let offset = mdhd.as_ptr() as usize - moov.as_ptr() as usize;
                    language = Some(base + offset as u64 + at);
                }
            }
            _ => {}
        }
        pos += size;
    }
    None
}

#[test]
fn audio_language_retag_preserves_original_audio_and_full_track_digest_input() {
    use super::decode::{copy_with_audio_language, mono_wav, original_s32};
    let input =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/gray-silence.mp4");
    let dir = tempfile::tempdir().unwrap();
    let output = dir.path().join(".retag.part");
    assert!(copy_with_audio_language(&input, &output, *b"rus", || false).unwrap());
    let before = std::fs::read(&input).unwrap();
    let after = std::fs::read(&output).unwrap();
    assert_eq!(before.len(), after.len());
    assert_eq!(before.iter().zip(&after).filter(|(l, r)| l != r).count(), 2);
    let info = metadata(&mut File::open(&output).unwrap(), after.len() as u64).unwrap();
    assert_eq!(info["streams"][1]["tags"]["language"], "rus");
    let channels = info["streams"][1]["channels"].as_u64().unwrap() as u32;
    let pcm = |path: &std::path::Path| {
        let mut data = Vec::new();
        let n = original_s32(
            path,
            48_000,
            channels,
            2_000_000,
            |b| data.extend_from_slice(b),
            || false,
        )
        .unwrap();
        assert_eq!(n, data.len() as u64);
        assert!(n > 0);
        data
    };
    assert_eq!(pcm(&input), pcm(&output));
    let mut wav = tempfile::tempfile().unwrap();
    assert_eq!(mono_wav(&output, 0, &mut wav, || false).unwrap(), 32_000);
    assert!(original_s32(&input, 48_000, channels, 100, |_| {}, || false).is_err());
}

#[test]
fn mp4_metadata_skips_auxiliary_timecode_and_cover_tracks_gracefully() {
    use std::io::Write;

    let fixture =
        std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/gray-silence.mp4");
    let raw = std::fs::read(&fixture).unwrap();
    // Locate top-level `moov` box in fixture and append an auxiliary `tmcd` (QuickTime timecode) `trak`.
    let mut pos = 0usize;
    let mut patched = Vec::with_capacity(raw.len() + 256);
    let mut added = false;
    while pos < raw.len() {
        let head_end = raw.len().min(pos + 16);
        let (name, prefix, sz_u64) = header(&raw[pos..head_end], (raw.len() - pos) as u64).unwrap();
        let sz = sz_u64 as usize;
        if &name == b"moov" {
            let mut hdlr_payload = vec![0u8; 24];
            hdlr_payload[8..12].copy_from_slice(b"tmcd");
            let mut stsd_payload = vec![0u8; 8];
            stsd_payload[7] = 1;
            let tmcd_entry = {
                let b = vec![0u8; 16];
                let mut e = ((8 + b.len()) as u32).to_be_bytes().to_vec();
                e.extend_from_slice(b"tmcd");
                e.extend_from_slice(&b);
                e
            };
            stsd_payload.extend_from_slice(&tmcd_entry);
            let box_wrap = |t: &[u8; 4], body: &[u8]| {
                let mut v = ((8 + body.len()) as u32).to_be_bytes().to_vec();
                v.extend_from_slice(t);
                v.extend_from_slice(body);
                v
            };
            let stbl = box_wrap(b"stbl", &box_wrap(b"stsd", &stsd_payload));
            let minf = box_wrap(b"minf", &stbl);
            let mdia = box_wrap(b"mdia", &[box_wrap(b"hdlr", &hdlr_payload), minf].concat());
            let aux_trak = box_wrap(b"trak", &mdia);
            let mut new_moov_body = raw[pos + prefix..pos + sz].to_vec();
            new_moov_body.extend_from_slice(&aux_trak);
            patched.extend_from_slice(&box_wrap(b"moov", &new_moov_body));
            added = true;
        } else {
            patched.extend_from_slice(&raw[pos..pos + sz]);
        }
        pos += sz;
    }
    assert!(added);
    let mut tmp = tempfile::tempfile().unwrap();
    tmp.write_all(&patched).unwrap();
    let report =
        metadata(&mut tmp, patched.len() as u64).expect("auxiliary tmcd track should be skipped");
    let streams = report["streams"].as_array().unwrap();
    assert_eq!(streams.len(), 2);
    assert_eq!(streams[0]["codec_name"], "h264");
    assert_eq!(streams[1]["codec_name"], "aac");
}
