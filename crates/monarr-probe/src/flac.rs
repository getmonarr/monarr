//! Bounded fixed-block FLAC metadata (RFC 9639 sections 8 and 9).
//! Cross-check STREAMINFO against the first and final frame. Intermediate
//! frames and the decoded MD5 remain the job of the integrity validator.
use crate::FlacTrackTags;
use serde_json::{json, Value};
use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};

const WINDOW: u64 = 128 * 1024;

struct Stream {
    block: u64,
    min_frame: u64,
    max_frame: u64,
    rate: u64,
    channels: u8,
    bits: u8,
    samples: u64,
    layout: &'static str,
}

fn u24(bytes: &[u8]) -> u64 {
    u64::from(u32::from_be_bytes([0, bytes[0], bytes[1], bytes[2]]))
}

fn parse_canonical_nonzero(value: &str) -> Option<u32> {
    let bytes = value.as_bytes();
    if bytes.is_empty() || !matches!(bytes[0], b'1'..=b'9') || !bytes.iter().all(u8::is_ascii_digit)
    {
        return None;
    }
    value.parse::<u32>().ok()
}

fn parse_number_tag(value: &str) -> Option<u32> {
    if let Some((number, total)) = value.split_once('/') {
        let number = parse_canonical_nonzero(number)?;
        let total = parse_canonical_nonzero(total)?;
        (number <= total).then_some(number)
    } else {
        parse_canonical_nonzero(value)
    }
}

fn parse_mbid(value: &str) -> Option<String> {
    let bytes = value.as_bytes();
    if bytes.len() != 36 {
        return None;
    }
    for (i, &b) in bytes.iter().enumerate() {
        if matches!(i, 8 | 13 | 18 | 23) {
            if b != b'-' {
                return None;
            }
        } else if !b.is_ascii_hexdigit() {
            return None;
        }
    }
    Some(value.to_ascii_lowercase())
}

fn set_unique<T>(slot: &mut Option<T>, value: Option<T>) -> Option<()> {
    if slot.is_some() {
        return None;
    }
    *slot = Some(value?);
    Some(())
}

fn parse_track_tag(tags: &mut FlacTrackTags, key: &str, value: &str) -> Option<()> {
    if key.eq_ignore_ascii_case("TRACKNUMBER") {
        set_unique(&mut tags.track, parse_number_tag(value))
    } else if key.eq_ignore_ascii_case("DISCNUMBER") {
        set_unique(&mut tags.disc, parse_number_tag(value))
    } else if key.eq_ignore_ascii_case("MUSICBRAINZ_TRACKID") {
        set_unique(&mut tags.recording_id, parse_mbid(value))
    } else if key.eq_ignore_ascii_case("MUSICBRAINZ_ALBUMID") {
        set_unique(&mut tags.release_id, parse_mbid(value))
    } else if key.eq_ignore_ascii_case("MUSICBRAINZ_RELEASETRACKID") {
        set_unique(&mut tags.release_track_id, parse_mbid(value))
    } else {
        Some(())
    }
}

// The channel mask can override the standard layout.
fn comments(
    data: &[u8],
    mask: &mut Option<u32>,
    mut track_tags: Option<&mut FlacTrackTags>,
) -> Option<()> {
    let rest = super::comments::parse(data, |key, value| {
        if key.eq_ignore_ascii_case("WAVEFORMATEXTENSIBLE_CHANNEL_MASK") {
            if mask.is_some() {
                return None;
            }
            *mask = Some(u32::from_str_radix(value.strip_prefix("0x")?, 16).ok()?);
        } else if let Some(tags) = track_tags.as_deref_mut() {
            parse_track_tag(tags, key, value)?;
        }
        Some(())
    })?;
    rest.is_empty().then_some(())
}

fn layout(channels: u8, mask: Option<u32>) -> Option<&'static str> {
    Some(match (channels, mask) {
        (1, None | Some(4)) => "mono",
        (2, None | Some(3)) => "stereo",
        (3, None | Some(7)) => "3.0",
        (3, Some(0xb)) => "2.1",
        (4, None | Some(0x33)) => "quad",
        (4, Some(0x107)) => "4.0",
        (5, None | Some(0x607)) => "5.0(side)",
        (5, Some(0x37)) => "5.0",
        (6, None | Some(0x60f)) => "5.1(side)",
        (6, Some(0x3f)) => "5.1",
        (7, None | Some(0x70f)) => "6.1",
        (8, None | Some(0x63f)) => "7.1",
        _ => return None,
    })
}

fn parse(
    prefix: &[u8],
    len: u64,
    mut track_tags: Option<&mut FlacTrackTags>,
) -> Option<(Stream, u64)> {
    let info = prefix.get(8..42)?;
    if !prefix.starts_with(b"fLaC") || prefix[4] & 0x7f != 0 || u24(&prefix[5..8]) != 34 {
        return None;
    }
    let block = u64::from(u16::from_be_bytes([info[0], info[1]]));
    let min_frame = u24(&info[4..7]);
    let max_frame = u24(&info[7..10]);
    let packed = u64::from_be_bytes(info[10..18].try_into().ok()?);
    let rate = packed >> 44;
    let channels = ((packed >> 41) & 7) as u8 + 1;
    let bits = ((packed >> 36) & 31) as u8 + 1;
    let samples = packed & ((1 << 36) - 1);
    if info[..2] != info[2..4]
        || !(16..=16384).contains(&block)
        || min_frame < 10
        || !(min_frame..=WINDOW).contains(&max_frame)
        || !(1..=384_000).contains(&rate)
        || !matches!(bits, 16 | 24)
        || samples == 0
    {
        return None;
    }
    let mut pos = 42;
    let mut last = prefix[4] & 128 != 0;
    let mut mask = None;
    let mut tags = false;
    let mut seek_table = None;
    for _ in 0..32 {
        if last {
            break;
        }
        let header = prefix.get(pos..pos + 4)?;
        last = header[0] & 128 != 0;
        pos += 4;
        let end = pos + u24(&header[1..]) as usize;
        let body = prefix.get(pos..end)?;
        match header[0] & 127 {
            1 if body.iter().all(|b| *b == 0) => {}
            3 if seek_table.is_none() && body.len() % 18 == 0 => seek_table = Some(body),
            4 if !tags => {
                comments(body, &mut mask, track_tags.as_deref_mut())?;
                tags = true;
            }
            // Pictures, cuesheets, duplicate and unknown blocks require FFprobe.
            _ => return None,
        }
        pos = end;
    }
    let bytes = len.checked_sub(pos as u64)?;
    let frames = samples.div_ceil(block);
    if !last
        || frames > (1 << 31)
        || bytes < (frames - 1) * min_frame + max_frame
        || bytes > (frames - 1) * max_frame + min_frame
    {
        return None;
    }
    let mut previous = None;
    for point in seek_table.unwrap_or_default().as_chunks::<18>().0 {
        let sample = u64::from_be_bytes(point[..8].try_into().ok()?);
        if sample != u64::MAX {
            let offset = u64::from_be_bytes(point[8..16].try_into().ok()?);
            if sample >= samples || offset >= bytes || previous.is_some_and(|n| n >= sample) {
                return None;
            }
        }
        previous = Some(sample);
    }
    let stream = Stream {
        block,
        min_frame,
        max_frame,
        rate,
        channels,
        bits,
        samples,
        layout: layout(channels, mask)?,
    };
    stream.header(prefix.get(pos..)?, 0)?;
    Some((stream, bytes))
}

// Fixed-size streams use a UTF-8-like encoding for 31-bit frame numbers.
fn frame_number(bytes: &[u8]) -> Option<(u64, usize)> {
    let first = *bytes.first()?;
    let n = first.leading_ones() as usize;
    if n == 0 {
        return Some((u64::from(first), 1));
    }
    if !(2..=6).contains(&n) {
        return None;
    }
    let mut value = u64::from(first & (0x7f >> n));
    for byte in bytes.get(1..n)? {
        if byte & 0xc0 != 0x80 {
            return None;
        }
        value = value << 6 | u64::from(byte & 63);
    }
    let min_bits = [7, 11, 16, 21, 26][n - 2];
    (value >= 1 << min_bits).then_some((value, n))
}

// Both FLAC checksums use the same bit order and a zero initial value.
// Checking the complete record including its big-endian CRC yields zero.
fn valid_crc(bytes: &[u8], width: u32, polynomial: u32) -> bool {
    let mut crc = 0u32;
    for byte in bytes {
        crc ^= u32::from(*byte) << (width - 8);
        for _ in 0..8 {
            crc <<= 1;
            if crc & (1 << width) != 0 {
                crc ^= polynomial;
            }
        }
    }
    crc & ((1 << width) - 1) == 0
}

impl Stream {
    fn header(&self, data: &[u8], expected: u64) -> Option<()> {
        if !data.starts_with(&[0xff, 0xf8]) {
            return None;
        }
        let (number, size) = frame_number(data.get(4..)?)?;
        let mut p = 4 + size;
        if number != expected || data[3] & 1 != 0 {
            return None;
        }
        let channels = match data[3] >> 4 {
            v @ 0..=7 => v + 1,
            8..=10 => 2,
            _ => return None,
        };
        let bits = match (data[3] >> 1) & 7 {
            0 => self.bits,
            4 => 16,
            6 => 24,
            _ => return None,
        };
        let block = match data[2] >> 4 {
            1 => 192,
            v @ 2..=5 => 144 << v,
            6 => {
                p += 1;
                u64::from(*data.get(p - 1)?) + 1
            }
            7 => {
                p += 2;
                u64::from(u16::from_be_bytes(data.get(p - 2..p)?.try_into().ok()?)) + 1
            }
            v @ 8..=15 => 1 << v,
            _ => return None,
        };
        let rate = match data[2] & 15 {
            0 => self.rate,
            v @ 1..=11 => [
                88200, 176400, 192000, 8000, 16000, 22050, 24000, 32000, 44100, 48000, 96000,
            ][usize::from(v - 1)],
            12 => {
                p += 1;
                u64::from(*data.get(p - 1)?) * 1000
            }
            v @ 13..=14 => {
                p += 2;
                u64::from(u16::from_be_bytes(data.get(p - 2..p)?.try_into().ok()?))
                    * if v == 14 { 10 } else { 1 }
            }
            _ => return None,
        };
        (channels == self.channels
            && bits == self.bits
            && rate == self.rate
            && block == self.block.min(self.samples - expected * self.block)
            && data.len() >= p + 3 + usize::from(channels)
            && valid_crc(data.get(..=p)?, 8, 0x07))
        .then_some(())
    }

    fn verify_last_frame(&self, tail: &[u8], bytes: u64) -> Option<()> {
        let last = (self.samples - 1) / self.block;
        let mut candidates = (0..=tail.len() - self.min_frame as usize).filter(|&i| {
            let before = bytes - (tail.len() - i) as u64;
            (last * self.min_frame..=last * self.max_frame).contains(&before)
                && self.header(&tail[i..], last).is_some()
        });
        let start = candidates.next()?;
        // Refuse ambiguous sync words before spending work on the frame CRC.
        if candidates.next().is_some() || !valid_crc(&tail[start..], 16, 0x8005) {
            return None;
        }
        Some(())
    }

    fn project(&self, len: u64) -> Value {
        let micros = (self.samples * 1_000_000 + self.rate / 2) / self.rate;
        let duration = format!("{}.{:06}", micros / 1_000_000, micros % 1_000_000);
        json!({
            "format": { "format_name": "flac", "duration": duration, "size": len.to_string(), "nb_streams": 1 },
            "streams": [{
                "index": 0, "codec_type": "audio", "codec_name": "flac", "channels": self.channels,
                "channel_layout": self.layout, "sample_rate": self.rate.to_string(),
                "sample_fmt": if self.bits == 16 { "s16" } else { "s32" },
                "bits_per_raw_sample": self.bits.to_string(), "time_base": format!("1/{}", self.rate),
                "duration_ts": self.samples, "duration": duration
            }]
        })
    }
}

fn verify_stream(
    file: &mut File,
    len: u64,
    track_tags: Option<&mut FlacTrackTags>,
) -> io::Result<Option<Stream>> {
    file.rewind()?;
    let mut prefix = vec![0; len.min(WINDOW) as usize];
    file.read_exact(&mut prefix)?;
    let Some((stream, bytes)) = parse(&prefix, len, track_tags) else {
        return Ok(None);
    };
    let count = stream.max_frame as usize;
    let audio_start = len - bytes;
    let frames = stream.samples.div_ceil(stream.block);
    // For multi-frame streams exceeding WINDOW (where the interior is not already covered by
    // prefix + tail), perform a bounded O(1) midpoint frame sync + CRC-8 integrity check so
    // zero-filled or corrupted interiors never pass header+tail probing.
    if len > WINDOW && frames >= 3 {
        let mid = audio_start + bytes / 2;
        let win_half = stream.max_frame.clamp(8192, WINDOW / 2);
        let win_start = mid.saturating_sub(win_half).max(audio_start);
        let win_end = mid.saturating_add(win_half).min(len);
        let win_len = (win_end - win_start) as usize;
        let mut mid_buf = vec![0u8; win_len];
        file.seek(SeekFrom::Start(win_start))?;
        file.read_exact(&mut mid_buf)?;
        let has_valid_mid_frame = (0..=mid_buf.len().saturating_sub(6)).any(|i| {
            mid_buf[i] == 0xff
                && (mid_buf[i + 1] & 0xfe) == 0xf8
                && crate::middle_frame::validate_flac_frame_header_at(
                    &mid_buf[i..],
                    stream.rate,
                    stream.channels,
                    stream.bits,
                )
                .is_some()
        });
        if !has_valid_mid_frame {
            return Ok(None);
        }
    }
    if len > WINDOW {
        file.seek(SeekFrom::Start(len - stream.max_frame))?;
        prefix.resize(count, 0);
        file.read_exact(&mut prefix)?;
    }
    if file.metadata()?.len() != len {
        return Ok(None);
    }
    Ok(stream
        .verify_last_frame(&prefix[prefix.len() - count..], bytes)
        .map(|()| stream))
}

pub(super) fn metadata(file: &mut File, len: u64) -> io::Result<Option<Value>> {
    Ok(verify_stream(file, len, None)?.map(|stream| stream.project(len)))
}

pub(super) fn track_tags(file: &mut File, len: u64) -> io::Result<Option<FlacTrackTags>> {
    let mut tags = FlacTrackTags::default();
    if verify_stream(file, len, Some(&mut tags))?.is_none() {
        return Ok(None);
    }
    Ok(Some(tags))
}

#[cfg(test)]
mod tests {
    // 400 silent mono samples generated at 8 kHz. Removed optional padding and comments.
    const SILENCE: &[u8] = b"fLaC\x80\0\0\"\x02@\x02@\0\0\r\0\0\r\x01\xf4\0\xf0\0\0\x01\x90\
        kC\x1b\xf2\xda|\x93\x12\xb3\xe5\xc2\x1eg\xf6Y\x1b\xff\xf8t\x08\0\x01\x8f$\0\0\0}_";

    #[test]
    fn flac_inconsistent_stream_info_truncation_and_bad_checksums_defer() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let probe = |bytes: &[u8]| {
            std::fs::write(file.path(), bytes).unwrap();
            crate::probe(file.path()).unwrap()
        };
        let metadata = probe(SILENCE).unwrap();
        assert_eq!(metadata["format"]["duration"], "0.050000");
        assert_eq!(metadata["streams"][0]["bits_per_raw_sample"], "16");
        for end in 0..SILENCE.len() {
            assert!(probe(&SILENCE[..end]).is_none(), "truncated at {end}");
        }
        for index in [4, 7, 8, 11, 14, 15, 18, 19, 20, 25, 42, 45, 46, 49, 51, 54] {
            let mut bytes = SILENCE.to_vec();
            bytes[index] ^= 1;
            assert!(probe(&bytes).is_none(), "changed byte {index}");
        }
    }

    #[test]
    fn flac_bounds_metadata_and_defers_unprojected_streams() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let accepts = |extra: &[u8]| {
            let mut bytes = SILENCE.to_vec();
            bytes[4] = 0;
            bytes.splice(42..42, extra.iter().copied());
            std::fs::write(file.path(), bytes).unwrap();
            crate::probe(file.path()).unwrap().is_some()
        };
        assert!(accepts(b"\x81\0\0\x01\0"));
        assert!(!accepts(b"\x81\xff\xff\xff")); // oversized padding
        assert!(!accepts(b"\x80\0\0\0")); // second STREAMINFO
        assert!(!accepts(b"\x84\0\0\x04\xff\xff\xff\xff")); // bad vendor size
        assert!(!accepts(b"\x86\0\0\0")); // embedded picture
        for tag in [
            "TITLE=sample",
            "metadata_block_picture=value",
            "WAVEFORMATEXTENSIBLE_CHANNEL_MASK=0x3",
        ] {
            let mut block = vec![0x84, 0, 0, 12 + tag.len() as u8];
            block.extend(0u32.to_le_bytes());
            block.extend(1u32.to_le_bytes());
            block.extend((tag.len() as u32).to_le_bytes());
            block.extend(tag.as_bytes());
            assert_eq!(accepts(&block), tag.starts_with("TITLE="));
        }
    }

    fn with_vorbis_comments(comments: &[&str]) -> Vec<u8> {
        let mut body = Vec::new();
        body.extend(0u32.to_le_bytes());
        body.extend((comments.len() as u32).to_le_bytes());
        for tag in comments {
            body.extend((tag.len() as u32).to_le_bytes());
            body.extend(tag.as_bytes());
        }
        let mut block = vec![0x84, 0, 0, 0];
        let len_bytes = (body.len() as u32).to_be_bytes();
        block[1..4].copy_from_slice(&len_bytes[1..4]);
        block.extend(body);

        let mut bytes = SILENCE.to_vec();
        bytes[4] = 0;
        bytes.splice(42..42, block);
        bytes
    }

    #[test]
    fn flac_track_tags_parses_synthetic_tags_and_ignores_untagged() {
        let file = tempfile::NamedTempFile::new().unwrap();

        std::fs::write(file.path(), SILENCE).unwrap();
        assert_eq!(
            crate::flac_track_tags(file.path()).unwrap(),
            Some(crate::FlacTrackTags::default())
        );

        let unrelated = with_vorbis_comments(&["TITLE=sample", "ARTIST=Test"]);
        std::fs::write(file.path(), unrelated).unwrap();
        assert_eq!(
            crate::flac_track_tags(file.path()).unwrap(),
            Some(crate::FlacTrackTags::default())
        );

        let tagged = with_vorbis_comments(&[
            "tracknumber=2/12",
            "DiscNumber=1",
            "musicbrainz_trackid=550E8400-E29B-41D4-A716-446655440000",
            "MUSICBRAINZ_ALBUMID=11111111-2222-3333-4444-555555555555",
            "MusicBrainz_ReleaseTrackId=aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee",
        ]);
        std::fs::write(file.path(), tagged).unwrap();
        assert_eq!(
            crate::flac_track_tags(file.path()).unwrap(),
            Some(crate::FlacTrackTags {
                track: Some(2),
                disc: Some(1),
                recording_id: Some("550e8400-e29b-41d4-a716-446655440000".into()),
                release_id: Some("11111111-2222-3333-4444-555555555555".into()),
                release_track_id: Some("aaaaaaaa-bbbb-cccc-dddd-eeeeeeeeeeee".into()),
            })
        );
        assert!(crate::probe(file.path()).unwrap().is_some());
    }

    #[test]
    fn flac_track_tags_rejects_malformed_duplicate_truncated_and_symlink() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let inspect = |bytes: &[u8]| {
            std::fs::write(file.path(), bytes).unwrap();
            crate::flac_track_tags(file.path()).unwrap()
        };

        for bad_tags in [
            &["TRACKNUMBER=1", "tracknumber=2"][..],
            &["TRACKNUMBER=1", "TRACKNUMBER=1"][..],
            &["DISCNUMBER=1", "DISCNUMBER=1"][..],
            &[
                "MUSICBRAINZ_TRACKID=550e8400-e29b-41d4-a716-446655440000",
                "musicbrainz_trackid=550e8400-e29b-41d4-a716-446655440000",
            ][..],
            &["TRACKNUMBER=0"][..],
            &["TRACKNUMBER=02"][..],
            &["TRACKNUMBER=2/0"][..],
            &["TRACKNUMBER=02/12"][..],
            &["TRACKNUMBER=13/12"][..],
            &["TRACKNUMBER=2/12/1"][..],
            &["TRACKNUMBER=abc"][..],
            &["DISCNUMBER=0"][..],
            &["DISCNUMBER=01"][..],
            &["DISCNUMBER=3/2"][..],
            &["MUSICBRAINZ_TRACKID=not-a-uuid"][..],
            &["MUSICBRAINZ_ALBUMID=550e8400-e29b-41d4-a716-44665544000\n"][..],
            &["MUSICBRAINZ_RELEASETRACKID="][..],
        ] {
            assert!(
                inspect(&with_vorbis_comments(bad_tags)).is_none(),
                "accepted {bad_tags:?}"
            );
        }

        let valid = with_vorbis_comments(&["TRACKNUMBER=2/12"]);
        assert!(inspect(&valid[..valid.len() - 1]).is_none());
        assert!(inspect(&valid[..41]).is_none());
        assert!(inspect(b"RIFF\x24\0\0\0WAVEfmt ").is_none());

        #[cfg(unix)]
        {
            std::fs::write(file.path(), &valid).unwrap();
            let dir = tempfile::tempdir().unwrap();
            let link = dir.path().join("link.flac");
            std::os::unix::fs::symlink(file.path(), &link).unwrap();
            assert!(crate::flac_track_tags(&link).unwrap().is_none());
        }
    }
}
