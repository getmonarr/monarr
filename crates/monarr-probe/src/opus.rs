//! Opus mapping and packet timing for the Ogg probe. See
//! [Opus packets](https://www.rfc-editor.org/rfc/rfc6716.html#section-3.2)
//! and [Ogg Opus timing](https://www.rfc-editor.org/rfc/rfc7845.html#section-4).

// RFC 7845 §5.1.1.2 speaker layouts and the corresponding standard libopus
// mappings (stream count, coupled count, then one index per output channel).
// Custom maps, silent channels and undefined layouts defer to FFprobe.
const MAPPINGS: [&[u8]; 8] = [
    &[1, 0, 0],
    &[1, 1, 0, 1],
    &[2, 1, 0, 2, 1],
    &[2, 2, 0, 1, 2, 3],
    &[3, 2, 0, 4, 1, 2, 3],
    &[4, 2, 0, 4, 1, 2, 3, 5],
    &[4, 3, 0, 4, 1, 2, 3, 5, 6],
    &[5, 3, 0, 6, 1, 2, 3, 4, 5, 7],
];

fn frame_length(payload: &mut &[u8]) -> Option<usize> {
    let (&n, rest) = payload.split_first()?;
    *payload = rest;
    if n < 252 {
        return Some(n as usize);
    }
    let (&extra, rest) = payload.split_first()?;
    *payload = rest;
    Some(n as usize + 4 * extra as usize)
}

// RFC 6716 §3.2 and Appendix B. For all but the final stream, the last
// frame length is explicit, and any padding precedes the next stream.
fn subpacket(packet: &[u8], delimited: bool) -> Option<(u64, &[u8])> {
    let (&toc, mut payload) = packet.split_first()?;
    let mut padding = 0;
    let config = toc >> 3;
    let frame_samples = match config {
        0..=11 => [480, 960, 1920, 2880][(config & 3) as usize],
        12..=15 => 480 << (config & 1),
        _ => 120 << (config & 3),
    };
    let (frames, variable) = match toc & 3 {
        0 => (1, false),
        1 => (2, false),
        2 => (2, true),
        _ => {
            let (&control, rest) = payload.split_first()?;
            payload = rest;
            if control & 64 != 0 {
                loop {
                    let (&n, rest) = payload.split_first()?;
                    padding += if n == 255 { 254 } else { n as usize };
                    payload = rest;
                    if padding > payload.len() {
                        return None;
                    }
                    if n != 255 {
                        break;
                    }
                }
            }
            ((control & 63) as usize, control & 128 != 0)
        }
    };
    let count = frames as u64 * frame_samples;
    if count == 0 || count > 5760 {
        return None;
    }
    let mut used = padding;
    if variable {
        for _ in 1..frames {
            used += frame_length(&mut payload)?;
        }
    }
    let equal_frames = if variable { 1 } else { frames };
    if delimited {
        used += equal_frames * frame_length(&mut payload)?;
        return Some((count, payload.get(used..)?));
    }
    let remaining = payload.len().checked_sub(used)?;
    (remaining % equal_frames == 0 && remaining / equal_frames <= 1275).then_some((count, &[]))
}

pub(super) fn samples(mut packet: &[u8], streams: u8) -> Option<u64> {
    let mut duration = None;
    for index in 0..streams {
        let (count, rest) = subpacket(packet, index + 1 < streams)?;
        if duration.is_some_and(|n| n != count) {
            return None;
        }
        duration = Some(count);
        packet = rest;
    }
    duration
}

#[derive(Default)]
pub(super) struct Stream {
    pub channels: u8,
    pub streams: u8,
    pub skip: u64,
}

impl Stream {
    pub fn identification(&mut self, header: &[u8]) -> Option<()> {
        if !header.starts_with(b"OpusHead\x01") {
            return None;
        }
        let channels = *header.get(9)?;
        let &mapping = MAPPINGS.get(channels.checked_sub(1)? as usize)?;
        self.streams = match header.get(18..)? {
            [0] if channels <= 2 => 1,
            [1, table @ ..] if table == mapping => mapping[0],
            _ => return None,
        };
        self.channels = channels;
        self.skip = u16::from_le_bytes([header[10], header[11]]) as u64;
        Some(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ogg::{crc, MAX_BYTES, MAX_PACKET};

    fn page(flags: u8, seq: u32, granule: u64, packet: &[u8]) -> Vec<u8> {
        let mut data = b"OggS\0".to_vec();
        data.push(flags);
        data.extend(granule.to_le_bytes());
        data.extend(42u32.to_le_bytes());
        data.extend(seq.to_le_bytes());
        data.extend([0; 4]);
        data.extend([1, u8::try_from(packet.len()).unwrap()]);
        data.extend(packet);
        let sum = crc(&data);
        data[22..26].copy_from_slice(&sum.to_le_bytes());
        data
    }

    fn headers(tag: &str) -> Vec<u8> {
        let mut data = page(2, 0, 0, b"OpusHead\x01\x01\x38\x01\x80\xbb\0\0\0\0\0");
        let mut tags = b"OpusTags\0\0\0\0\x01\0\0\0".to_vec();
        tags.extend((tag.len() as u32).to_le_bytes());
        tags.extend(tag.as_bytes());
        data.extend(page(0, 1, 0, &tags));
        data
    }

    #[test]
    fn opus_checks_page_order_trim_checksums_and_bounds() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let probe = |bytes: &[u8]| {
            std::fs::write(file.path(), bytes).unwrap();
            crate::probe(file.path()).unwrap()
        };
        let mut prefix = headers("TITLE=fixture");
        let silence = b"\xf8\xff\xfe";
        prefix.extend(page(0, 2, 960, silence));
        let tail = page(4, 3, 1752, silence);
        let good = [prefix.as_slice(), tail.as_slice()].concat();
        let report = probe(&good).unwrap();
        assert_eq!(report["streams"][0]["tags"]["TITLE"], "fixture");
        assert_eq!(report["format"]["duration"], "0.036500");
        for size in 0..good.len() {
            assert!(probe(&good[..size]).is_none(), "length {size}");
        }
        for (flags, seq, granule) in [
            (0, 3, 1752), // missing EOS
            (5, 3, 1752), // continued packet
            (4, 4, 1752), // gap
            (4, 3, 960),  // impossible end trim
            (4, 3, 1921), // exceeds decoded time
        ] {
            assert!(
                probe(&[prefix.clone(), page(flags, seq, granule, silence)].concat()).is_none()
            );
        }
        let mut foreign = tail.clone();
        foreign[14] ^= 1;
        foreign[22..26].fill(0);
        let sum = crc(&foreign);
        foreign[22..26].copy_from_slice(&sum.to_le_bytes());
        assert!(probe(&[prefix, foreign].concat()).is_none());
        assert!(probe(&good.repeat(2)).is_none()); // chained streams
        for pos in [22, 46, good.len() - 1] {
            let mut corrupt = good.clone();
            corrupt[pos] ^= 1;
            assert!(probe(&corrupt).is_none());
        }
        for tag in [
            "METADATA_BLOCK_PICTURE=x",
            "coverart=y",
            "CHAPTER001=t",
            "invalid",
        ] {
            assert!(probe(&[headers(tag), page(4, 2, 960, silence)].concat()).is_none());
        }
        std::fs::write(file.path(), &good).unwrap();
        file.as_file().set_len(MAX_BYTES + 1).unwrap();
        assert!(crate::probe(file.path()).unwrap().is_none());
    }

    #[test]
    fn opus_packet_sizes_cannot_invent_duration() {
        for packet in [
            &[][..],
            &[1, 1],
            &[2, 252],
            &[2, 2, 1],
            &[3, 0],
            &[3, 13],
            &[3, 66, 255],
            &[3, 130, 20, 1],
        ] {
            assert!(samples(packet, 1).is_none(), "{packet:?}");
        }
        assert!(samples(&vec![0; 1277], 1).is_none());
        assert_eq!(samples(&[3, 66, 1, 10, 20, 0], 1), Some(960));
        assert_eq!(samples(&[3, 130, 1, 10, 20, 30], 1), Some(960));
    }

    #[test]
    fn opus_mapped_streams_must_agree_on_packet_duration() {
        let mut head = b"OpusHead\x01\x03\x38\x01\x80\xbb\0\0\0\0\x01\x02\x01\0\x02\x01".to_vec();
        let mut stream = Stream::default();
        stream.identification(&head).unwrap();
        assert_eq!(crate::ogg::layout(stream.channels), Some("3.0"));
        assert_eq!(stream.streams, 2);
        for (pos, value) in [(9, 0), (9, 9), (18, 255), (19, 0), (20, 3), (22, 1)] {
            let original = std::mem::replace(&mut head[pos], value);
            assert!(Stream::default().identification(&head).is_none());
            head[pos] = original;
        }
        for len in 0..head.len() {
            assert!(Stream::default().identification(&head[..len]).is_none());
        }
        // Padded CBR and VBR packets with explicit last-frame lengths.
        for first in [
            &[3, 66, 1, 1, 10, 20, 0][..],
            &[3, 130, 1, 2, 10, 20, 30],
            &[2, 1, 2, 10, 20, 30],
            &[1, 1, 10, 20],
            &[8, 1, 10],
        ] {
            assert_eq!(samples(&[first, &[8, 30]].concat(), 2), Some(960));
            assert!(samples(&[first, &[0, 30]].concat(), 2).is_none());
            assert!(samples(first, 2).is_none());
        }
        assert!(samples(&[8, 252], 2).is_none());
        assert!(samples(&[8, 2, 0, 8], 2).is_none());
    }

    #[test]
    fn opus_continued_packets_require_contiguous_pages_and_bounded_payloads() {
        let file = tempfile::NamedTempFile::new().unwrap();
        let probe = |bytes: &[u8]| {
            std::fs::write(file.path(), bytes).unwrap();
            crate::probe(file.path()).unwrap()
        };
        let prefix = headers("TITLE=continued");
        let mut first = [0; 255];
        first[0] = 0xf8;
        let tail = page(5, 3, 960, &[1]);
        let partial = page(0, 2, u64::MAX, &first);
        let probe_pair = |a: &[u8], b: &[u8]| probe(&[&prefix, a, b].concat());
        let result = probe_pair(&partial, &tail).unwrap();
        assert_eq!(result["streams"][0]["duration_ts"], 960);
        assert!(probe_pair(&page(0, 2, 0, &first), &tail).is_none());
        assert!(probe_pair(&partial, &page(4, 3, 960, &[1])).is_none());
        assert!(probe_pair(&partial, &page(5, 4, 960, &[1])).is_none());
        assert!(probe_pair(&partial, &page(5, 3, 960, &first)).is_none());
        // A zero-length final lace ends a packet of exactly 255 bytes.
        assert!(probe_pair(&partial, &page(5, 3, 960, &[])).is_some());

        let mut oversized = page(2, 0, 0, b"OpusHead\x01\x01\x38\x01\x80\xbb\0\0\0\0\0");
        let mut tag = [0; 255];
        tag[..8].copy_from_slice(b"OpusTags");
        oversized.extend(page(0, 1, u64::MAX, &tag));
        let pages = (MAX_PACKET / 255 + 1) as u32;
        for seq in 2..=pages {
            oversized.extend(page(1, seq, u64::MAX, &[0; 255]));
        }
        oversized.extend(page(1, pages + 1, 0, &[]));
        oversized.extend(page(4, pages + 2, 960, b"\xf8\xff\xfe"));
        assert!(probe(&oversized).is_none());
    }
}
