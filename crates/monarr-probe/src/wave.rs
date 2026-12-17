//! Strict RIFF/RF64 WAVE. Seek over samples and ancillary chunks and
//! decline unrecognized layouts, embedded streams or contradictory sizes.
use serde_json::{json, Value};
use std::io::{self, Read, Seek, SeekFrom};

struct Pcm {
    channels: u16,
    layout: Option<&'static str>,
    rate: u32,
    bytes_per_second: u32,
    align: u16,
    bits: u16,
    codec: &'static str,
    sample_fmt: &'static str,
    float: bool,
}

// Equal channel counts can mean different speaker positions. Only report a
// layout when an explicit WAVE_FORMAT_EXTENSIBLE mask identifies it.
fn layout(mask: u32) -> Option<&'static str> {
    Some(match mask {
        0x004 => "mono",
        0x003 => "stereo",
        0x00b => "2.1",
        0x007 => "3.0",
        0x103 => "3.0(back)",
        0x107 => "4.0",
        0x033 => "quad",
        0x603 => "quad(side)",
        0x00f => "3.1",
        0x037 => "5.0",
        0x607 => "5.0(side)",
        0x10f => "4.1",
        0x03f => "5.1",
        0x60f => "5.1(side)",
        0x707 => "6.0",
        0x6c3 => "6.0(front)",
        0x137 => "hexagonal",
        0x70f => "6.1",
        0x13f => "6.1(back)",
        0x6cb => "6.1(front)",
        0x637 => "7.0",
        0x6c7 => "7.0(front)",
        0x63f => "7.1",
        0x0ff => "7.1(wide)",
        0x6cf => "7.1(wide-side)",
        0x737 => "octagonal",
        _ => return None,
    })
}

impl Pcm {
    fn parse(fmt: &[u8; 40], size: u32) -> Option<Self> {
        let word = |i| u16::from_le_bytes([fmt[i], fmt[i + 1]]);
        let channels = word(2);
        let rate = u32::from_le_bytes(fmt[4..8].try_into().ok()?);
        let bytes_per_second = u32::from_le_bytes(fmt[8..12].try_into().ok()?);
        let align = word(12);
        let bits = word(14);
        let (tag, layout) = match (word(0), size) {
            (tag, 16 | 18) if matches!(channels, 1 | 2) && word(16) == 0 => (tag, None),
            (0xfffe, 40)
                if word(16) == 22
                    && word(18) == bits
                    && fmt[26..] == [0, 0, 0, 0, 16, 0, 128, 0, 0, 170, 0, 56, 155, 113] =>
            {
                let mask = u32::from_le_bytes(fmt[20..24].try_into().ok()?);
                if mask.count_ones() != u32::from(channels) {
                    return None;
                }
                (word(24), Some(layout(mask)?))
            }
            _ => return None,
        };
        let (codec, sample_fmt) = match (tag, bits) {
            (1, 8) => ("pcm_u8", "u8"),
            (1, 16) => ("pcm_s16le", "s16"),
            (1, 24) => ("pcm_s24le", "s32"),
            (1, 32) => ("pcm_s32le", "s32"),
            (3, 32) => ("pcm_f32le", "flt"),
            (3, 64) => ("pcm_f64le", "dbl"),
            _ => return None,
        };
        if !(1..=384_000).contains(&rate)
            || align != channels * (bits / 8)
            || rate * u32::from(align) != bytes_per_second
        {
            return None;
        }
        Some(Self {
            channels,
            layout,
            rate,
            bytes_per_second,
            align,
            bits,
            codec,
            sample_fmt,
            float: tag == 3,
        })
    }

    fn project(self, len: u64, bytes: u64, fact: Option<u32>, ds64: Option<u64>) -> Option<Value> {
        let frames = bytes.checked_div(u64::from(self.align))?;
        if frames == 0
            || frames * u64::from(self.align) != bytes
            || ds64.is_some_and(|count| count != frames)
        {
            return None;
        }
        match fact {
            Some(u32::MAX) if ds64.is_some() => {}
            Some(count) if u64::from(count) == frames => {}
            None if !self.float || ds64.is_some() => {}
            _ => return None,
        }
        // RF64 sample counts can overflow 64 bits when scaled to microseconds.
        let rate = u128::from(self.rate);
        let micros = (u128::from(frames) * 1_000_000 + rate / 2) / rate;
        if micros > i64::MAX as u128 {
            return None;
        }
        let duration = format!("{}.{:06}", micros / 1_000_000, micros % 1_000_000);
        let bitrate = i64::try_from(u128::from(len) * 8_000_000 / micros).ok()?;
        let mut stream = json!({
            "index": 0, "codec_type": "audio", "codec_name": self.codec,
            "channels": self.channels, "sample_rate": self.rate.to_string(),
            "sample_fmt": self.sample_fmt, "time_base": format!("1/{}", self.rate),
            "bits_per_sample": self.bits, "bit_rate": (self.bytes_per_second * 8).to_string(),
            "duration_ts": frames, "duration": duration
        });
        if let Some(layout) = self.layout {
            stream["channel_layout"] = json!(layout);
        }
        Some(json!({
            "format": { "format_name": "wav", "duration": duration, "size": len.to_string(),
                "nb_streams": 1, "bit_rate": bitrate.to_string() },
            "streams": [stream]
        }))
    }
}

pub(super) fn metadata(
    file: &mut (impl Read + Seek),
    len: u64,
    head: &[u8; 12],
) -> io::Result<Option<Value>> {
    let rf64 = &head[..4] == b"RF64";
    let size = u32::from_le_bytes(head[4..8].try_into().unwrap());
    if len < 12 || (rf64 && size != u32::MAX) || (!rf64 && u64::from(size) + 8 != len) {
        return Ok(None);
    }
    let mut pos = 12;
    let mut pcm: Option<Pcm> = None;
    let mut fact = None;
    let mut ds64 = None;
    for _ in 0..32 {
        if len - pos < 8 {
            break;
        }
        let mut header = [0; 8];
        file.seek(SeekFrom::Start(pos))?;
        file.read_exact(&mut header)?;
        let size = u32::from_le_bytes(header[4..].try_into().unwrap());
        let kind = &header[..4];
        if rf64 && pos == 12 && kind != b"ds64" {
            break;
        }
        pos += 8;
        if kind == b"data" {
            let bytes = match ds64 {
                Some((bytes, _)) if size == u32::MAX => bytes,
                None if !rf64 && size != u32::MAX => u64::from(size),
                _ => break,
            };
            if bytes.checked_add(bytes & 1) != Some(len - pos) {
                break;
            }
            return Ok(pcm.and_then(|p| p.project(len, bytes, fact, ds64.map(|(_, n)| n))));
        }
        // An extended non-data chunk would require a ds64 table entry.
        if size == u32::MAX {
            break;
        }
        let padded = u64::from(size) + u64::from(size & 1);
        if padded > len - pos {
            break;
        }
        match kind {
            // Only the data chunk may need an extended size. Reject an
            // additional lookup table, duplicate ds64 or inconsistent length.
            b"ds64" if rf64 && pos == 20 && size == 28 => {
                let mut ds = [0; 28];
                file.read_exact(&mut ds)?;
                let word = |i| u64::from_le_bytes(ds[i..i + 8].try_into().unwrap());
                if word(0) != len - 8 || ds[24..] != [0; 4] {
                    break;
                }
                ds64 = Some((word(8), word(16)));
            }
            b"fmt " if pcm.is_none() && size <= 40 => {
                let mut fmt = [0; 40];
                file.read_exact(&mut fmt[..size as usize])?;
                pcm = Pcm::parse(&fmt, size);
                if pcm.is_none() {
                    break;
                }
            }
            b"fact" if pcm.is_some() && fact.is_none() && size == 4 => {
                let mut raw = [0; 4];
                file.read_exact(&mut raw)?;
                fact = Some(u32::from_le_bytes(raw));
            }
            b"JUNK" | b"PAD " => {}
            b"LIST" if size >= 4 => {
                let mut kind = [0; 4];
                file.read_exact(&mut kind)?;
                if &kind != b"INFO" {
                    break;
                }
            }
            _ => break,
        }
        pos += padded;
    }
    Ok(None)
}
