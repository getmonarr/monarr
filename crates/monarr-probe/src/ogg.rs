//! Single-stream Ogg metadata. Check every page so a chained or
//! multiplexed file cannot supply an unrelated end marker. The two codecs
//! share Ogg framing, continuation, granule checks and the resource limits.
//! See [Ogg framing](https://www.rfc-editor.org/rfc/rfc3533.html#section-6).
use super::{opus, vorbis};
use serde_json::{json, Map, Value};
use std::fs::File;
use std::io::{self, BufReader, Read, Seek};

pub(super) const MAX_BYTES: u64 = 8 * 1024 * 1024;
const MAX_PAGES: u32 = 4096;
const PAGE_HEADER: usize = 27;
const PAGE_LIMIT: usize = PAGE_HEADER + 255 + 255 * 255;
pub(super) const MAX_PACKET: usize = 128 * 1024;

// Opus mapping families 0/1 and Vorbis I share this channel ordering.
pub(super) fn layout(channels: u8) -> Option<&'static str> {
    ["mono", "stereo", "3.0", "quad", "5.0", "5.1", "6.1", "7.1"]
        .get(channels.checked_sub(1)? as usize)
        .copied()
}

const CRC_TABLE: [u32; 256] = {
    let mut table = [0; 256];
    let mut i = 0;
    while i < table.len() {
        let mut word = (i as u32) << 24;
        let mut bit = 0;
        while bit < 8 {
            word = (word << 1) ^ if word >> 31 != 0 { 0x04c11db7 } else { 0 };
            bit += 1;
        }
        table[i] = word;
        i += 1;
    }
    table
};

fn crc_step(mut acc: u32, data: &[u8]) -> u32 {
    for &b in data {
        acc = (acc << 8) ^ CRC_TABLE[((acc >> 24) as u8 ^ b) as usize];
    }
    acc
}

// RFC 3533 section 6. The Ogg CRC is unreflected, with zero initial and
// final masks. The checksum field itself is cleared before calculation.
pub(super) fn crc(data: &[u8]) -> u32 {
    crc_step(0, data)
}

/// Zero-allocation Ogg page CRC-32 hashing `[..22]`, `[0; 4]`, `[26..]` sequentially.
pub(super) fn crc_page(data: &[u8]) -> u32 {
    debug_assert!(data.len() >= PAGE_HEADER);
    let acc = crc_step(0, &data[..22]);
    let acc = crc_step(acc, &[0u8; 4]);
    crc_step(acc, &data[26..])
}

enum Codec {
    Opus(opus::Stream),
    Vorbis(vorbis::Stream),
}

impl Codec {
    fn identification(body: &[u8]) -> Option<Self> {
        if body.starts_with(b"OpusHead") {
            let mut stream = opus::Stream::default();
            stream.identification(body)?;
            Some(Self::Opus(stream))
        } else {
            Some(Self::Vorbis(vorbis::Stream::identification(body)?))
        }
    }

    fn samples(&mut self, packet: &[u8]) -> Option<u64> {
        match self {
            Self::Opus(s) => opus::samples(packet, s.streams),
            Self::Vorbis(s) => s.samples(packet),
        }
    }

    fn ready(&self) -> bool {
        match self {
            Self::Opus(_) => true,
            Self::Vorbis(s) => s.ready(),
        }
    }
}

#[derive(Default)]
struct Stream {
    serial: [u8; 4],
    codec: Option<Codec>,
    decoded: u64,
    pending: Vec<u8>,
    have_tags: bool,
    tags: Map<String, Value>,
}

impl Stream {
    fn tag(tags: &mut Map<String, Value>, key: &str, value: &str) -> Option<()> {
        if key.eq_ignore_ascii_case("WAVEFORMATEXTENSIBLE_CHANNEL_MASK")
            || key
                .get(..7)
                .is_some_and(|k| k.eq_ignore_ascii_case("CHAPTER"))
        {
            return None;
        }
        // Preserve the spelling used by FFprobe. Duplicate keys can be
        // joined or normalized differently by different decoder versions.
        if key.eq_ignore_ascii_case("title") || key.eq_ignore_ascii_case("language") {
            if value.is_empty() || tags.keys().any(|k| k.eq_ignore_ascii_case(key)) {
                return None;
            }
            tags.insert(key.to_owned(), Value::String(value.to_owned()));
        }
        Some(())
    }

    // Both mappings dedicate the first page to identification.
    fn page(&mut self, data: &mut [u8], sequence: u32, last: bool) -> Option<()> {
        let sum = u32::from_le_bytes(data[22..26].try_into().ok()?);
        data[22..26].fill(0);
        let flags = if sequence == 0 {
            2
        } else if last {
            4
        } else {
            0
        };
        let flags = flags | u8::from(!self.pending.is_empty());
        if &data[..5] != b"OggS\0"
            || data[5] != flags
            || data[18..22] != sequence.to_le_bytes()
            || crc(data) != sum
        {
            return None;
        }
        let granule = u64::from_le_bytes(data[6..14].try_into().ok()?);
        let (laces, body) = data[PAGE_HEADER..].split_at(data[26] as usize);
        if laces.is_empty() || (last && *laces.last()? == 255) {
            return None;
        }
        if sequence == 0 {
            if last || granule != 0 || laces.len() != 1 {
                return None;
            }
            self.serial.copy_from_slice(&data[14..18]);
            self.codec = Some(Codec::identification(body)?);
            return Some(());
        }
        if data[14..18] != self.serial {
            return None;
        }
        let header_page = !self.have_tags || !self.codec.as_ref()?.ready();
        if header_page && last {
            return None;
        }
        let mut start = 0;
        let mut end = 0;
        let mut completed = None;
        for &n in laces {
            end += n as usize;
            if n == 255 {
                continue;
            }
            // Borrow complete packets directly. Only a page break requires
            // reassembly, bounded independently of the file size.
            let part = &body[start..end];
            let packet = if self.pending.is_empty() {
                part
            } else {
                self.append(part)?;
                &self.pending
            };
            let codec = self.codec.as_mut()?;
            if !self.have_tags {
                let magic: &[u8] = match codec {
                    Codec::Opus(_) => b"OpusTags",
                    Codec::Vorbis(_) => b"\x03vorbis",
                };
                let rest = super::comments::parse(packet.strip_prefix(magic)?, |k, v| {
                    Self::tag(&mut self.tags, k, v)
                })?;
                match codec {
                    Codec::Opus(_) if rest.iter().any(|&v| v != 0) => return None,
                    Codec::Vorbis(_) if rest != [1] => return None,
                    _ => {}
                }
                self.have_tags = true;
                completed = Some(0);
            } else if !codec.ready() {
                let Codec::Vorbis(s) = codec else {
                    return None;
                };
                s.setup(packet)?;
                completed = Some(0);
            } else {
                // OpusTags and the last Vorbis setup packet must finish the
                // page. Audio starts with a fresh page in either mapping.
                if header_page {
                    return None;
                }
                let count = codec.samples(packet)?;
                self.decoded += count;
                completed = Some(count);
            }
            self.pending.clear();
            start = end;
        }
        if start < end {
            if header_page && self.have_tags && self.codec.as_ref()?.ready() {
                return None;
            }
            self.append(&body[start..end])?;
        }
        let Some(final_packet) = completed else {
            // No packet ended here, so this page cannot advance the clock.
            return (granule == u64::MAX).then_some(());
        };
        // Final trimming may remove samples only within the final packet.
        if last {
            let skip = match self.codec.as_ref()? {
                Codec::Opus(s) => s.skip,
                Codec::Vorbis(_) => 0,
            };
            if granule <= skip || granule <= self.decoded - final_packet || granule > self.decoded {
                return None;
            }
            self.decoded = granule;
        }
        (self.decoded == granule).then_some(())
    }

    fn append(&mut self, bytes: &[u8]) -> Option<()> {
        if self.pending.len() + bytes.len() > MAX_PACKET {
            return None;
        }
        self.pending.extend_from_slice(bytes);
        Some(())
    }

    fn project(self, bytes: u64) -> Option<Value> {
        // FFprobe reports end granules including Opus pre-skip. The stream
        // duration uses its floating time base, the container rounds to µs.
        let (codec, channels, rate, nominal) = match self.codec? {
            Codec::Opus(s) => ("opus", s.channels, 48_000, None),
            Codec::Vorbis(s) => ("vorbis", s.channels, s.rate, s.nominal),
        };
        let layout = layout(channels)?;
        let micros = (self.decoded * 1_000_000 + rate / 2) / rate;
        let mut audio = json!({
            "index": 0, "codec_type": "audio", "codec_name": codec,
            "channels": channels, "channel_layout": layout,
            "sample_rate": rate.to_string(), "sample_fmt": "fltp", "time_base": format!("1/{rate}"),
            "duration_ts": self.decoded,
            "duration": format!("{:.6}", self.decoded as f64 * (1.0 / rate as f64))
        });
        if let Some(nominal) = nominal {
            audio["bit_rate"] = Value::String(nominal.to_string());
        }
        if !self.tags.is_empty() {
            audio["tags"] = Value::Object(self.tags);
        }
        Some(json!({
            "format": {
                "format_name": "ogg", "nb_streams": 1, "size": bytes.to_string(),
                "duration": format!("{}.{:06}", micros / 1_000_000, micros % 1_000_000),
                "bit_rate": (bytes * 8_000_000).checked_div(micros)?.to_string(),
            },
            "streams": [audio]
        }))
    }
}

pub(super) fn metadata(file: &mut File, len: u64) -> io::Result<Option<Value>> {
    if len > MAX_BYTES {
        return Ok(None);
    }
    let before = file.metadata()?;
    file.rewind()?;
    let mut reader = BufReader::with_capacity(64 * 1024, file.take(len));
    let mut page = vec![0; PAGE_LIMIT];
    let mut remaining = len as usize;
    let mut stream = Stream::default();
    for sequence in 0..MAX_PAGES {
        if remaining < PAGE_HEADER {
            return Ok(None);
        }
        reader.read_exact(&mut page[..PAGE_HEADER])?;
        let header = PAGE_HEADER + page[26] as usize;
        if header > remaining {
            return Ok(None);
        }
        reader.read_exact(&mut page[PAGE_HEADER..header])?;
        let size = header
            + page[PAGE_HEADER..header]
                .iter()
                .map(|&n| n as usize)
                .sum::<usize>();
        if size > remaining {
            return Ok(None);
        }
        reader.read_exact(&mut page[header..size])?;
        remaining -= size;
        if stream
            .page(&mut page[..size], sequence, remaining == 0)
            .is_none()
        {
            return Ok(None);
        }
        if remaining == 0 {
            let after = reader.get_ref().get_ref().metadata()?;
            if after.len() != len || before.modified()? != after.modified()? {
                return Ok(None);
            }
            return Ok(stream.project(len));
        }
    }
    Ok(None)
}
