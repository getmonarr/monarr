//! Frame-level ADTS and uncompressed AIFF inventory. No codec decoding.
use serde_json::{json, Value};
use std::{
    fs::File,
    io::{self, BufReader, Read, Seek, SeekFrom},
};

fn report(
    container: &str,
    codec: &str,
    rate: u32,
    channels: u32,
    samples: u64,
    bits: u32,
) -> Value {
    let duration = format!("{:.6}", samples as f64 / rate as f64);
    json!({"format":{"format_name":container,"duration":duration},
        "streams":[{"index":0,"codec_type":"audio","codec_name":codec,"channels":channels,
            "sample_rate":rate.to_string(),"duration":duration,"duration_ts":samples,
            "time_base":format!("1/{rate}"),"bits_per_sample":bits}]})
}

pub(super) fn adts(file: &mut File, len: u64) -> io::Result<Option<Value>> {
    if len > 256 << 20 {
        return Ok(None);
    }
    file.rewind()?;
    let mut input = BufReader::new(file);
    let mut remaining = len;
    let mut parameters = None;
    let mut count = 0u64;
    while remaining > 0 {
        if remaining < 7 || count >= 1_000_000 {
            return Ok(None);
        }
        let mut b = [0u8; 7];
        input.read_exact(&mut b)?;
        // AAC-LC with one raw block per frame and explicit channel configuration.
        if b[0] != 255 || b[1] & 0xf6 != 0xf0 || b[2] >> 6 != 1 || b[6] & 3 != 0 {
            return Ok(None);
        }
        let rate = [
            96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
        ]
        .get(((b[2] >> 2) & 15) as usize)
        .copied();
        let Some(rate) = rate else {
            return Ok(None);
        };
        let channels = match ((b[2] & 1) << 2) | (b[3] >> 6) {
            0 => return Ok(None),
            7 => 8,
            c => c as u32,
        };
        let size = ((u64::from(b[3]) & 3) << 11) | (u64::from(b[4]) << 3) | (u64::from(b[5]) >> 5);
        if size <= if b[1] & 1 == 0 { 9 } else { 7 }
            || size > remaining
            || parameters
                .replace((rate, channels))
                .is_some_and(|old| old != (rate, channels))
        {
            return Ok(None);
        }
        input.seek_relative((size - 7) as i64)?;
        remaining -= size;
        count += 1;
    }
    Ok(parameters
        .filter(|_| count >= 2)
        .map(|(rate, ch)| report("aac", "aac", rate, ch, count * 1024, 0)))
}

pub(super) fn aiff(file: &mut File, len: u64, head: &[u8; 12]) -> io::Result<Option<Value>> {
    if u32::from_be_bytes(head[4..8].try_into().unwrap()) as u64 + 8 != len {
        return Ok(None);
    }
    let mut pos = 12;
    let mut params = None;
    let mut payload = None;
    for _ in 0..1024 {
        if pos == len {
            break;
        }
        if len - pos < 8 {
            return Ok(None);
        }
        file.seek(SeekFrom::Start(pos))?;
        let mut h = [0; 8];
        file.read_exact(&mut h)?;
        let n = u64::from(u32::from_be_bytes(h[4..].try_into().unwrap()));
        pos += 8 + n + (n & 1);
        if pos > len {
            return Ok(None);
        }
        match &h[..4] {
            b"COMM" => {
                if n != 18 || params.is_some() {
                    return Ok(None);
                }
                let mut b = [0; 18];
                file.read_exact(&mut b)?;
                let ch = u32::from(u16::from_be_bytes([b[0], b[1]]));
                let frames = u64::from(u32::from_be_bytes(b[2..6].try_into().unwrap()));
                let bits = u32::from(u16::from_be_bytes([b[6], b[7]]));
                let exponent = u16::from_be_bytes([b[8], b[9]]);
                if !(16383..=16402).contains(&exponent) || !(1..=64).contains(&ch) || frames == 0 {
                    return Ok(None);
                }
                let mantissa = u64::from_be_bytes(b[10..].try_into().unwrap());
                let shift = 63 - (exponent - 16383);
                let rate = mantissa >> shift;
                if rate << shift != mantissa || mantissa >> 63 != 1 || rate > 768000 {
                    return Ok(None);
                }
                let codec = match bits {
                    8 => "pcm_s8",
                    16 => "pcm_s16be",
                    24 => "pcm_s24be",
                    32 => "pcm_s32be",
                    _ => return Ok(None),
                };
                params = Some((codec, rate as u32, ch, frames, bits));
            }
            b"SSND" => {
                if n < 8 || payload.is_some() {
                    return Ok(None);
                }
                let mut data = [0; 8];
                file.read_exact(&mut data)?;
                if data != [0; 8] {
                    return Ok(None);
                }
                payload = Some(n - 8);
            }
            _ => {}
        }
    }
    Ok(params
        .filter(|(_, _, ch, frames, bits)| {
            pos == len && payload == Some(frames * u64::from(ch * bits / 8))
        })
        .map(|(codec, rate, ch, frames, bits)| report("aiff", codec, rate, ch, frames, bits)))
}

#[test]
fn standalone_audio_boundaries() {
    let tmp = tempfile::NamedTempFile::new().unwrap();
    let check = |bytes: &[u8]| {
        std::fs::write(tmp.path(), bytes).unwrap();
        crate::probe(tmp.path()).unwrap()
    };
    let aac = [255, 241, 0x4c, 0x80, 1, 0x1f, 0xfc, 0].repeat(2);
    assert_eq!(check(&aac).unwrap()["streams"][0]["sample_rate"], "48000");
    assert!(check(&aac[..15]).is_none());
    let aiff=b"FORM\0\0\0\x32AIFFCOMM\0\0\0\x12\0\x02\0\0\0\x01\0\x10\x40\x0e\xac\x44\0\0\0\0\0\0SSND\0\0\0\x0c\0\0\0\0\0\0\0\0\0\0\0\0";
    assert_eq!(check(aiff).unwrap()["streams"][0]["sample_rate"], "44100");
    assert!(check(&aiff[..57]).is_none());
}
