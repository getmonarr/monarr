//! Single-track AAC-LC in a non-fragmented, self-contained MP4. Defer other
//! structures to the full MP4 inventory. Only read atom headers and the movie
//! table, never allocate by an unchecked sample count or media-data size.
use super::{aac, atoms, header, single, u32_at, Atom, MAX_MOOV};
use crate::Mp4Timing;
use serde_json::{json, Value};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::Range;

pub(crate) fn audio_metadata(
    file: &mut File,
    len: u64,
    timing: Mp4Timing,
) -> io::Result<Option<Value>> {
    let mut pos = 0;
    let mut movie = None;
    let mut media = Vec::new();
    for _ in 0..64 {
        if pos == len {
            break;
        }
        let remaining = len - pos;
        let mut bytes = [0; 16];
        let size = remaining.min(16) as usize;
        file.seek(SeekFrom::Start(pos))?;
        file.read_exact(&mut bytes[..size])?;
        let Some((name, prefix, size)) = header(&bytes[..size], remaining) else {
            return Ok(None);
        };
        let start = pos + prefix as u64;
        let length = size - prefix as u64;
        match &name {
            b"ftyp" if pos == 0 && (8..=256).contains(&length) && length.is_multiple_of(4) => {}
            b"free" | b"skip" => {}
            b"moov" if movie.is_none() && size <= MAX_MOOV => {
                let mut buffer = vec![0; length as usize];
                file.seek(SeekFrom::Start(start))?;
                file.read_exact(&mut buffer)?;
                movie = Some(buffer);
            }
            b"mdat" if length > 0 => media.push(start..pos + size),
            _ => return Ok(None),
        }
        pos += size;
    }
    Ok(match movie {
        Some(movie) if pos == len && !media.is_empty() => project(&movie, &media, len, timing),
        _ => None,
    })
}

// Duplicate standalone boxes, unrecognized structural extensions and
// fragmentation cannot be resolved unambiguously by this projection.
fn fields<'a>(data: &'a [u8], allowed: &[[u8; 4]]) -> Option<Vec<Atom<'a>>> {
    let list = atoms(data)?;
    if list.len() > allowed.len()
        || list.iter().enumerate().any(|(i, (name, _))| {
            !allowed.contains(name) || list[..i].iter().any(|(other, _)| other == name)
        })
    {
        return None;
    }
    Some(list)
}

fn tags(data: &[u8]) -> Option<Value> {
    let user = fields(data, &[*b"meta"])?;
    let meta = single(&user, b"meta")?;
    let children = fields(meta.get(4..)?, &[*b"hdlr", *b"ilst"])?;
    if u32_at(meta, 0)? != 0 || single(&children, b"hdlr")?.get(8..12)? != b"mdir" {
        return None;
    }
    let mut result = json!({});
    for (name, value) in atoms(single(&children, b"ilst")?)? {
        let key = match &name {
            b"\xa9nam" => "title",
            b"\xa9ART" => "artist",
            b"\xa9alb" => "album",
            b"aART" => "album_artist",
            b"\xa9wrt" => "composer",
            b"cprt" => "copyright",
            b"\xa9grp" => "grouping",
            b"\xa9lyr" => "lyrics",
            b"trkn" => "track",
            b"disk" => "disc",
            b"\xa9too" => "encoder",
            b"\xa9cmt" => "comment",
            b"\xa9gen" => "genre",
            b"\xa9day" => "date",
            _ => return None, // includes attached cover art
        };
        let item = fields(value, &[*b"data"])?;
        let text = single(&item, b"data")?;
        if result.get(key).is_some() || text.len() > 4096 || u32_at(text, 4)? != 0 {
            return None;
        }
        if matches!(key, "track" | "disc") {
            // iTunes uses a binary pair of big-endian 16-bit integers with
            // reserved zero words. An absent total is encoded as zero.
            if text.len() != 16 || text[..10] != [0; 10] || text[14..] != [0; 2] {
                return None;
            }
            let index = u16::from_be_bytes([text[10], text[11]]);
            let total = u16::from_be_bytes([text[12], text[13]]);
            if index == 0 || (total != 0 && index > total) {
                return None;
            }
            result[key] = match total {
                0 => json!(index.to_string()),
                _ => json!(format!("{index}/{total}")),
            };
            continue;
        }
        if u32_at(text, 0)? != 1 {
            return None;
        }
        let content = std::str::from_utf8(text.get(8..)?).ok()?;
        if content.is_empty() || content.contains('\0') {
            return None;
        }
        result[key] = json!(content);
    }
    Some(result)
}

fn entries(data: &[u8], width: usize) -> Option<&[u8]> {
    let count = u32_at(data, 4)? as usize;
    let rows = data.get(8..)?;
    (u32_at(data, 0)? == 0 && count > 0 && count.checked_mul(width)? == rows.len()).then_some(rows)
}

enum SampleSizes<'a> {
    Fixed(u32),
    Packed { bits: u32, data: &'a [u8] },
}

impl<'a> SampleSizes<'a> {
    fn parse(table: &[Atom<'a>]) -> Option<(u32, Self)> {
        let (data, compact) = match (single(table, b"stsz"), single(table, b"stz2")) {
            (Some(data), None) => (data, false),
            (None, Some(data)) => (data, true),
            _ => return None,
        };
        let field = u32_at(data, 4)?;
        let count = u32_at(data, 8)?;
        if u32_at(data, 0)? != 0 || count == 0 {
            return None;
        }
        let data = &data[12..];
        let bits = match (compact, field) {
            (false, 0) => 32,
            (false, 1..=65536) if data.is_empty() => return Some((count, Self::Fixed(field))),
            // The high three bytes of this word are reserved in stz2.
            (true, 4 | 8 | 16) => field,
            _ => return None,
        };
        if data.len() as u64 != (u64::from(bits) * u64::from(count)).div_ceil(8)
            || (bits == 4 && count % 2 != 0 && data.last()? & 15 != 0)
        {
            return None;
        }
        Some((count, Self::Packed { bits, data }))
    }

    fn chunk_bytes(&self, mut samples: Range<u32>) -> Option<u64> {
        let (bits, data) = match *self {
            // Fixed sizes can describe billions of samples in a 20-byte box.
            Self::Fixed(size) => {
                return Some(u64::from(samples.end - samples.start) * u64::from(size))
            }
            Self::Packed { bits, data } => (bits, data),
        };
        // The table length and sample range are checked before this walk.
        samples.try_fold(0u64, |bytes, index| {
            let i = index as usize;
            let size = match bits {
                4 => {
                    let pair = *data.get(i / 2)?;
                    u32::from(if i.is_multiple_of(2) {
                        pair >> 4
                    } else {
                        pair & 15
                    })
                }
                8 => u32::from(*data.get(i)?),
                16 => u32::from(u16::from_be_bytes(
                    data.get(2 * i..2 * i + 2)?.try_into().ok()?,
                )),
                32 => u32_at(data, 4 * i)?,
                _ => return None,
            };
            (1..=65536)
                .contains(&size)
                .then_some(bytes + u64::from(size))
        })
    }
}

// Walk the run-length encoded sample-to-chunk map once, without expanding
// any counts into an allocation. Every chunk must start at the next byte
// of local media, and each mdat must end exactly on a chunk boundary.
fn chunks(table: &[Atom<'_>], media: &[Range<u64>]) -> Option<u32> {
    let (total, sizes) = SampleSizes::parse(table)?;
    let (offsets, width) = match (single(table, b"stco"), single(table, b"co64")) {
        (Some(data), None) => (data, 4),
        (None, Some(data)) => (data, 8),
        _ => return None,
    };
    let mut offsets = entries(offsets, width)?.chunks_exact(width);
    let limit = offsets.len() + 1;
    let mut runs = entries(single(table, b"stsc")?, 12)?
        .as_chunks::<12>()
        .0
        .iter()
        .peekable();
    let mut consumed = 0u32;
    let mut extents = media.iter();
    let mut extent = extents.next()?;
    let mut position = extent.start;
    let mut first = 1;
    while let Some(run) = runs.next() {
        let end = match runs.peek() {
            Some(next) => u32_at(*next, 0)? as usize,
            None => limit,
        };
        let count = u32_at(run, 4)?;
        if u32_at(run, 0)? as usize != first
            || end <= first
            || end > limit
            || count == 0
            || u32_at(run, 8)? != 1
        {
            return None;
        }
        for _ in first..end {
            if position == extent.end {
                extent = extents.next()?;
                position = extent.start;
            }
            let offset = offsets.next()?;
            let offset = if width == 4 {
                u64::from(u32_at(offset, 0)?)
            } else {
                u64::from_be_bytes(offset.try_into().ok()?)
            };
            let next = consumed.checked_add(count)?;
            if offset != position || next > total {
                return None;
            }
            position = position.checked_add(sizes.chunk_bytes(consumed..next)?)?;
            consumed = next;
            if position > extent.end {
                return None;
            }
        }
        first = end;
    }
    (consumed == total && position == extent.end && extents.next().is_none()).then_some(total)
}

fn samples(table: &[Atom<'_>], media: &[Range<u64>]) -> Option<(u32, u64)> {
    let count = chunks(table, media)?;
    let timing = single(table, b"stts")?;
    if u32_at(timing, 0)? != 0 || u32_at(timing, 12)? != 1024 {
        return None;
    }
    let full = u32_at(timing, 8)?;
    let tail = match (u32_at(timing, 4)?, timing.len()) {
        (1, 16) if full == count => 0,
        (2, 24) if full == count - 1 && u32_at(timing, 16)? == 1 => u32_at(timing, 20)?,
        _ => return None,
    };
    if tail >= 1024 || (full != count && tail == 0) {
        return None;
    }
    // Only the standard one-packet audio pre-roll group is understood.
    // In particular, never treat a protected sample group as clear AAC.
    match (single(table, b"sgpd"), single(table, b"sbgp")) {
        (None, None) => {}
        (Some(group), Some(map))
            if group == b"\x01\0\0\0roll\0\0\0\x02\0\0\0\x01\xff\xff"
                && map.len() == 20
                && map[..12] == *b"\0\0\0\0roll\0\0\0\x01"
                && u32_at(map, 12)? == count
                && u32_at(map, 16)? == 1 => {}
        _ => return None,
    }
    Some((count, u64::from(full) * 1024 + u64::from(tail)))
}

#[test]
fn m4a_sample_sizes_must_reconcile_at_each_chunk_boundary() {
    // Sizes 4, 2 and 3. The second chunk starts in the low nibble.
    let offsets = b"\0\0\0\0\0\0\0\x02\0\0\0\x18\0\0\0\x24";
    let runs: Vec<u8> = [0u32, 2, 1, 1, 1, 2, 2, 1]
        .into_iter()
        .flat_map(u32::to_be_bytes)
        .collect();
    let mut table: Vec<Atom<'_>> = vec![(*b"stco", offsets), (*b"stsc", &runs)];
    let media = [24..28, 36..41];
    let compact = b"\0\0\0\0\0\0\0\x04\0\0\0\x03\x42\x30";
    table.push((*b"stz2", compact));
    assert_eq!(chunks(&table, &media), Some(3));
    for (i, byte) in [(4, 1), (7, 5), (11, 4), (12, 0x24), (12, 0x40), (13, 0x31)] {
        let mut bad = *compact;
        bad[i] = byte;
        let mut invalid = table.clone();
        invalid[2].1 = &bad;
        assert!(chunks(&invalid, &media).is_none());
    }
    let fixed = b"\0\0\0\0\0\0\0\x04\0\0\0\x03";
    table.push((*b"stsz", fixed));
    assert!(chunks(&table, &media).is_none());
}

fn project(movie: &[u8], media: &[Range<u64>], len: u64, timing: Mp4Timing) -> Option<Value> {
    let root = fields(movie, &[*b"mvhd", *b"trak", *b"udta"])?;
    let mvhd = single(&root, b"mvhd")?;
    let trak = fields(single(&root, b"trak")?, &[*b"tkhd", *b"edts", *b"mdia"])?;
    let tkhd = single(&trak, b"tkhd")?;
    let mdia = fields(single(&trak, b"mdia")?, &[*b"mdhd", *b"hdlr", *b"minf"])?;
    let mdhd = single(&mdia, b"mdhd")?;
    let hdlr = single(&mdia, b"hdlr")?;
    if mvhd.len() != 100
        || u32_at(mvhd, 0)? != 0
        || u32_at(mvhd, 12)? != 1000
        || tkhd.len() != 84
        || u32_at(tkhd, 0)? != 3
        || u32_at(tkhd, 12)? != 1
        || mdhd.len() != 24
        || u32_at(mdhd, 0)? != 0
        || hdlr.get(8..12)? != b"soun"
    {
        return None;
    }
    let handler = std::str::from_utf8(hdlr.get(24..)?.strip_suffix(&[0])?).ok()?;
    if handler.is_empty() || handler.len() > 128 || handler.contains('\0') {
        return None;
    }
    let language = u16::from_be_bytes(mdhd[20..22].try_into().ok()?);
    let code = [10, 5, 0].map(|shift| (((language >> shift) & 31_u16) as u8) + 96);
    if language & 0x8000 != 0 || !code.iter().all(u8::is_ascii_lowercase) {
        return None;
    }
    let minf = fields(single(&mdia, b"minf")?, &[*b"smhd", *b"dinf", *b"stbl"])?;
    let dinf = fields(single(&minf, b"dinf")?, &[*b"dref"])?;
    if single(&minf, b"smhd")? != [0; 8]
        || single(&dinf, b"dref")? != b"\0\0\0\0\0\0\0\x01\0\0\0\x0curl \0\0\0\x01"
    {
        return None;
    }
    let table = fields(
        single(&minf, b"stbl")?,
        &[
            *b"stsd", *b"stts", *b"stsc", *b"stsz", *b"stz2", *b"stco", *b"co64", *b"sgpd",
            *b"sbgp",
        ],
    )?;
    let stsd = single(&table, b"stsd")?;
    if u32_at(stsd, 0)? != 0 || u32_at(stsd, 4)? != 1 {
        return None;
    }
    let entry = single(&fields(stsd.get(8..)?, &[*b"mp4a"])?, b"mp4a")?;
    if entry.get(..16)? != b"\0\0\0\0\0\0\0\x01\0\0\0\0\0\0\0\0" {
        return None;
    }
    fields(entry.get(28..)?, &[*b"esds", *b"btrt"])?;
    let (rate, channels) = aac(entry, true)?;
    let layout = match channels {
        1 => "mono",
        2 => "stereo",
        3 => "3.0",
        4 => "4.0",
        5 => "5.0",
        6 => "5.1",
        8 => "7.1",
        _ => return None,
    };
    if u32_at(mdhd, 12)? != rate || u32_at(entry, 24)? != if rate <= 65535 { rate << 16 } else { 0 }
    {
        return None;
    }
    let rate = u64::from(rate);
    let ms = u64::from(u32_at(mvhd, 16)?);
    let ticks = u64::from(u32_at(mdhd, 16)?);
    if ticks == 0 || ms != u64::from(u32_at(tkhd, 20)?) {
        return None;
    }
    let (count, encoded) = samples(&table, media)?;
    // The sample table always counts the AAC priming packet. With an edit,
    // FFmpeg 4.4 omits it from mdhd while 6.1 includes it. Reconcile both
    // with the edit and track clocks independently of the encoder tag.
    let duration = if let Some(edts) = single(&trak, b"edts") {
        let edits = fields(edts, &[*b"elst"])?;
        let elst = single(&edits, b"elst")?;
        let edit_ms = u64::from(u32_at(elst, 8)?);
        let presented = encoded.checked_sub(1024)?;
        if elst.len() != 20
            || u32_at(elst, 0)? != 0
            || u32_at(elst, 4)? != 1
            || u32_at(elst, 12)? != 1024
            || u32_at(elst, 16)? != 65536
            || edit_ms == 0
            || (ticks != presented && ticks != encoded)
            || edit_ms != presented * 1000 / rate
            || ms != (presented * 1000).div_ceil(rate)
        {
            return None;
        }
        (edit_ms * rate + 500) / 1000
    } else {
        if ticks != encoded || ms != (ticks * 1000).div_ceil(rate) {
            return None;
        }
        ticks
    };
    let bytes: u64 = media.iter().map(|m| m.end - m.start).sum();
    let micros = (duration * 1_000_000 + rate / 2) / rate;
    // Select the reader's clock independently of which muxer wrote the file.
    let format_us = match timing {
        Mp4Timing::MovieHeader => ms * 1000,
        Mp4Timing::Presentation => micros,
    };
    let mut format = json!({
        "format_name":"mov,mp4,m4a,3gp,3g2,mj2", "nb_streams":1, "size":len.to_string(),
        "duration":format!("{}.{:06}", format_us / 1_000_000, format_us % 1_000_000),
        "bit_rate":(u128::from(len) * 8_000_000 / u128::from(format_us)).to_string()
    });
    if let Some(user) = single(&root, b"udta") {
        format["tags"] = tags(user)?;
    }
    Some(json!({"format": format, "streams": [{
        "index": 0, "codec_type": "audio", "codec_name": "aac", "codec_tag_string": "mp4a",
        "profile": "LC", "sample_rate": rate.to_string(), "channels": channels, "channel_layout":layout,
        "time_base":format!("1/{rate}"), "duration_ts":duration,
        "duration":format!("{}.{:06}", micros/1_000_000,micros%1_000_000),
        "bit_rate":(bytes.checked_mul(8 * rate)? / ticks).to_string(), "nb_frames":count.to_string(),
        "disposition":{"default":1,"forced":0}, "tags":{"language":std::str::from_utf8(&code).ok()?,"handler_name":handler}
    }]}))
}

#[test]
fn m4a_ffprobe_5_and_6_use_distinct_format_clocks_for_one_aac_edit() {
    // Synthetic metadata only. At 48 kHz, 59,259 samples plus one priming packet
    // give a 1,235 ms movie header and a 1,234 ms presentation edit.
    fn atom(tag: &[u8; 4], payload: &[u8]) -> Vec<u8> {
        let size = u32::try_from(payload.len() + 8).unwrap().to_be_bytes();
        [&size[..], tag, payload].concat()
    }
    fn words(values: &[u32]) -> Vec<u8> {
        values.iter().copied().flat_map(u32::to_be_bytes).collect()
    }
    let mut mvhd = words(&[0, 0, 0, 1000, 1235]);
    mvhd.resize(100, 0);
    let mut tkhd = words(&[3, 0, 0, 1, 0, 1235]);
    tkhd.resize(84, 0);
    let edts = atom(b"elst", &words(&[0, 1, 1234, 1024, 65536]));
    let mdhd = words(&[0, 0, 0, 48000, 60283, 0x55c40000]);
    let mut handler = vec![0; 24];
    handler[8..12].copy_from_slice(b"soun");
    handler.extend(b"SoundHandler\0");
    let mut esds = vec![0, 0, 0, 0, 3, 25, 0, 1, 0, 4, 17, 0x40, 0x15];
    esds.extend([0; 11]);
    esds.extend([5, 2, 0x11, 0x88, 6, 1, 2]);
    let mut entry = words(&[0, 1, 0, 0, 0, 0, 48000 << 16]);
    entry.extend(atom(b"esds", &esds));
    let table = [
        atom(b"stsd", &[words(&[0, 1]), atom(b"mp4a", &entry)].concat()),
        atom(b"stts", &words(&[0, 2, 58, 1024, 1, 891])),
        atom(b"stsc", &words(&[0, 1, 1, 59, 1])),
        atom(b"stsz", &words(&[0, 1, 59])),
        atom(b"stco", &words(&[0, 1, 24])),
    ]
    .concat();
    let minf = [
        atom(b"smhd", &[0; 8]),
        atom(
            b"dinf",
            &atom(b"dref", b"\0\0\0\0\0\0\0\x01\0\0\0\x0curl \0\0\0\x01"),
        ),
        atom(b"stbl", &table),
    ]
    .concat();
    let mdia = [
        atom(b"mdhd", &mdhd),
        atom(b"hdlr", &handler),
        atom(b"minf", &minf),
    ]
    .concat();
    let trak = [
        atom(b"tkhd", &tkhd),
        atom(b"edts", &edts),
        atom(b"mdia", &mdia),
    ]
    .concat();
    let movie = [atom(b"mvhd", &mvhd), atom(b"trak", &trak)].concat();
    let bytes = [
        atom(b"ftyp", b"M4A \0\0\0\0"),
        atom(b"mdat", &[0; 59]),
        atom(b"moov", &movie),
    ]
    .concat();
    let tmp = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(tmp.path(), &bytes).unwrap();
    for (version, duration, ms) in [
        ("ffprobe version 5.1.9-0+deb12u1", "1.235000", 1235),
        ("ffprobe version 6.1.2", "1.234000", 1234),
    ] {
        let timing = Mp4Timing::from_banner(version.as_bytes()).unwrap();
        let native = crate::probe_with_mp4_timing(tmp.path(), timing)
            .unwrap()
            .unwrap();
        assert_eq!(native["format"]["duration"], duration);
        assert_eq!(
            native["format"]["bit_rate"],
            (bytes.len() * 8000 / ms).to_string()
        );
        assert_eq!(native["streams"][0]["duration"], "1.234000");
        assert_eq!(native["streams"][0]["duration_ts"], 59232);
    }
}
