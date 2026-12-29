//! Single-program MPEG-TS writing shared by library HLS and Live TV.
//! All inputs are already-authorized samples. The muxer never opens files.
use crate::fragmented::{Sample, Track};
use std::io;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
const MAX_ACCESS: usize = 8 * 1024 * 1024;
const MAX_SEGMENT: usize = 16 * 1024 * 1024;
fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}
pub const RATES: [u32; 13] = [
    96000, 88200, 64000, 48000, 44100, 32000, 24000, 22050, 16000, 12000, 11025, 8000, 7350,
];

/// Convert an absolute track timestamp into the nearest 90 kHz tick.
/// Fractional frame periods must never be rounded before multiplying by
/// the frame index. Doing that at 44.1 kHz would lose seconds in a movie.
pub fn timestamp_ticks(value: i64, scale: u32) -> io::Result<i64> {
    if scale == 0 {
        return Err(invalid("zero timestamp scale"));
    }
    let numerator = i128::from(value) * 90_000 + i128::from(scale / 2);
    i64::try_from(numerator.div_euclid(i128::from(scale))).map_err(io::Error::other)
}

pub fn crc(data: &[u8]) -> u32 {
    let mut value = u32::MAX;
    for &byte in data {
        value ^= u32::from(byte) << 24;
        for _ in 0..8 {
            value = if value >> 31 != 0 {
                (value << 1) ^ 0x04c11db7
            } else {
                value << 1
            };
        }
    }
    value
}

const VIDEO: u16 = 256;
const AUDIO: u16 = 257;

fn descriptor(bytes: &[u8], tag: u8) -> Result<&[u8]> {
    if bytes.first() != Some(&tag) {
        return Err("unexpected MPEG descriptor".into());
    }
    let mut size = 0;
    for i in 1..=4 {
        let octet = *bytes.get(i).ok_or("short descriptor length")?;
        size = (size << 7) | usize::from(octet & 127);
        if octet & 128 == 0 {
            return Ok(bytes
                .get(i + 1..i + 1 + size)
                .ok_or("short MPEG descriptor")?);
        }
    }
    Err("invalid MPEG descriptor length".into())
}

/// AAC-LC configuration for wrapping access units in ADTS.
#[derive(Clone, Copy)]
pub struct AdtsConfig {
    frequency: u8,
    channels: u8,
}
impl AdtsConfig {
    pub fn rate(self) -> u32 {
        RATES[self.frequency as usize]
    }
    pub fn parse(data: &[u8]) -> Result<Self> {
        let es = descriptor(data.get(4..).ok_or("short ESDS")?, 3)?;
        if es.len() < 3 || es[2] & 0xe0 != 0 {
            return Err("unsupported ES descriptor".into());
        }
        let dec = descriptor(&es[3..], 4)?;
        if dec.len() < 13 || dec[0] != 0x40 {
            return Err("expected MPEG-4 Audio".into());
        }
        let asc = descriptor(&dec[13..], 5)?;
        Self::from_asc(asc)
    }
    pub fn from_asc(asc: &[u8]) -> Result<Self> {
        if asc.len() < 2 || asc[0] >> 3 != 2 || asc[1] & 7 != 0 {
            return Err("expected AAC-LC".into());
        }
        let aac = Self {
            frequency: ((asc[0] & 7) << 1) | (asc[1] >> 7),
            channels: (asc[1] >> 3) & 15,
        };
        if aac.frequency >= 13 || !(1..=6).contains(&aac.channels) {
            return Err("invalid AAC parameters".into());
        }
        Ok(aac)
    }
    pub fn adts(self, data: &[u8]) -> Result<Vec<u8>> {
        let len = data.len() + 7;
        if len > 8191 {
            return Err("AAC frame too large for ADTS".into());
        }
        let mut out = vec![
            0xff,
            0xf1,
            0x40 | (self.frequency << 2) | (self.channels >> 2),
            (self.channels << 6) | ((len >> 11) as u8),
            (len >> 3) as u8,
            ((len as u8) << 5) | 31,
            252,
        ];
        out.extend_from_slice(data);
        Ok(out)
    }
}

pub struct AvcPacketizer {
    length: usize,
    parameter_sets: Vec<u8>,
}
impl AvcPacketizer {
    pub fn parse(config: &[u8]) -> Result<Self> {
        let avcc = rust_h264::nal::parse_avcc_config(config)?;
        if avcc.sps_nals.len() != 1 || avcc.pps_nals.len() != 1 || config.len() > 65536 {
            return Err("unsupported AVC configuration".into());
        }
        let mut rest = config.get(6..).ok_or("truncated AVC configuration")?;
        let mut parameter_sets = Vec::new();
        for kind in [7, 8] {
            let size = u16::from_be_bytes(rest.get(..2).ok_or("short parameter set")?.try_into()?)
                as usize;
            let nal = rest.get(2..2 + size).ok_or("short AVC header")?;
            if nal.is_empty() || nal[0] & 31 != kind {
                return Err("invalid parameter set".into());
            }
            parameter_sets.extend_from_slice(&[0, 0, 0, 1]);
            parameter_sets.extend_from_slice(nal);
            if kind == 7 {
                rest = rest.get(3 + size..).ok_or("missing PPS")?;
            }
        }
        Ok(Self {
            length: avcc.length_size,
            parameter_sets,
        })
    }
    pub fn annex_b(&self, mut data: &[u8], key: bool) -> Result<Vec<u8>> {
        if data.len() > MAX_ACCESS {
            return Err("AVC sample limit".into());
        }
        let mut out = vec![0, 0, 0, 1, 9, 0xf0];
        if key {
            out.extend_from_slice(&self.parameter_sets)
        }
        let mut count = 0;
        let mut picture = false;
        while !data.is_empty() {
            let n = data
                .get(..self.length)
                .ok_or("missing NAL prefix")?
                .iter()
                .fold(0usize, |n, &b| n * 256 + usize::from(b));
            let nal = data
                .get(self.length..self.length.checked_add(n).ok_or("NAL length overflow")?)
                .ok_or("invalid AVC packet")?;
            count += 1;
            if n == 0 || count > 2048 || nal[0] & 128 != 0 {
                return Err("invalid NAL count".into());
            }
            match nal[0] & 31 {
                9 => {}
                1 | 5 | 6 | 12 => {
                    if matches!(nal[0] & 31, 1 | 5) {
                        if key != (nal[0] & 31 == 5) {
                            return Err("unsupported AVC recovery point".into());
                        }
                        picture = true;
                    }
                    out.extend_from_slice(&[0, 0, 0, 1]);
                    out.extend_from_slice(nal);
                }
                _ => return Err("unsupported AVC unit".into()),
            }
            data = &data[self.length + n..];
        }
        if !picture {
            return Err("no coded picture".into());
        }
        Ok(out)
    }
}

fn timestamp(out: &mut Vec<u8>, tag: u8, t: u64) {
    out.extend_from_slice(&[
        (tag << 4) | (((t >> 29) as u8) & 14) | 1,
        (t >> 22) as u8,
        ((t >> 14) as u8) | 1,
        (t >> 7) as u8,
        ((t << 1) as u8) | 1,
    ]);
}

#[derive(Default)]
pub struct TsWriter {
    counters: [u8; 4],
    language: Option<[u8; 3]>,
    dolby: Option<bool>,
    video_only: bool,
    last_tables: Option<u64>,
}
impl TsWriter {
    /// Set the ISO 639-2 code and optional Dolby type. false is AC-3 and true is E-AC-3.
    pub fn new(language: Option<[u8; 3]>, dolby: Option<bool>) -> Self {
        Self {
            language,
            dolby,
            ..Self::default()
        }
    }

    /// Append one Annex-B access unit, Dolby sync frame or ADTS frame using
    /// timestamps in 90 kHz ticks. The writer owns program-table cadence,
    /// PCR and continuity counters for this client across segment boundaries.
    pub fn write(
        &mut self,
        out: &mut Vec<u8>,
        video: bool,
        key: bool,
        dts: u64,
        pts: u64,
        data: &[u8],
    ) -> io::Result<()> {
        if data.is_empty()
            || data.len() > MAX_ACCESS
            || !video && (self.video_only || data.len() > 65527 || pts != dts)
            || pts.abs_diff(dts) > 180000
            || dts > 7 * 86400 * 90000
            || pts > 7 * 86400 * 90000
        {
            return Err(invalid("invalid transport sample"));
        }
        let max_packets = (data.len() + 27).div_ceil(184) + 2;
        if out.len() + max_packets * 188 > MAX_SEGMENT {
            return Err(invalid("transport segment limit"));
        }
        if self.last_tables.is_none_or(|prev| dts >= prev + 9000) || video && key {
            self.tables(out);
            self.last_tables = Some(dts);
        }
        self.pes(out, video, key, dts, pts, data);
        Ok(())
    }

    // Packetize one PSI section or PES. Adaptation fields fill only the unused tail.
    fn push(
        &mut self,
        out: &mut Vec<u8>,
        id: u16,
        mut data: &[u8],
        mut pcr: Option<u64>,
        key: bool,
    ) {
        let cc = &mut self.counters[match id {
            0 => 0,
            4096 => 1,
            VIDEO => 2,
            _ => 3,
        }];
        let mut first = true;
        while !data.is_empty() {
            let mut b = [0xff; 188];
            b[0] = 0x47;
            b[1] = (id >> 8) as u8 | if first { 64 } else { 0 };
            b[2] = id as u8;
            let take = data.len().min(if pcr.is_some() { 176 } else { 184 });
            b[3] = if take == 184 { 16 } else { 48 } | *cc;
            *cc = (*cc + 1) & 15;
            if take < 184 {
                b[4] = (183 - take) as u8;
                if take < 183 {
                    b[5] = 0;
                }
            }
            if let Some(t) = pcr.take() {
                b[5] = if key { 0x50 } else { 0x10 };
                b[6..12].copy_from_slice(&[
                    (t >> 25) as u8,
                    (t >> 17) as u8,
                    (t >> 9) as u8,
                    (t >> 1) as u8,
                    ((t << 7) as u8) | 126,
                    0,
                ]);
            }
            b[188 - take..].copy_from_slice(&data[..take]);
            data = &data[take..];
            out.extend_from_slice(&b);
            first = false;
        }
    }
    fn tables(&mut self, out: &mut Vec<u8>) {
        let mut pat = vec![0, 0, 0xb0, 13, 0, 1, 0xc1, 0, 0, 0, 1, 0xf0, 0];
        pat.extend_from_slice(&crc(&pat[1..]).to_be_bytes());
        let mut pmt = vec![
            0, 2, 0xb0, 0, 0, 1, 0xc1, 0, 0, 0xe1, 0, 0xf0, 0, 0x1b, 0xe1, 0, 0xf0, 0,
        ];
        if !self.video_only {
            pmt.extend_from_slice(&[15, 0xe1, 1, 0xf0, 0]);
            if let Some(enhanced) = self.dolby {
                pmt[18] = if enhanced { 0x87 } else { 0x81 };
                pmt.extend_from_slice(&[5, 4]);
                pmt.extend_from_slice(if enhanced { b"EAC3" } else { b"AC-3" });
            }
            if let Some(code) = self.language {
                pmt.extend_from_slice(&[10, 4, code[0], code[1], code[2], 0]);
            }
            pmt[22] = (pmt.len() - 23) as u8;
        }
        // Exclude the four-byte pointer/header and include the four-byte CRC.
        pmt[3] = pmt.len() as u8;
        pmt.extend_from_slice(&crc(&pmt[1..]).to_be_bytes());
        self.push(out, 0, &pat, None, false);
        self.push(out, 4096, &pmt, None, false);
    }
    fn pes(&mut self, out: &mut Vec<u8>, video: bool, key: bool, dts: u64, pts: u64, data: &[u8]) {
        let mut pes = vec![
            0,
            0,
            1,
            if video {
                0xe0
            } else if self.dolby.is_some() {
                0xbd
            } else {
                0xc0
            },
        ];
        let len = if video { 0 } else { (data.len() + 8) as u16 };
        pes.extend_from_slice(&len.to_be_bytes());
        let both = dts != pts;
        pes.extend_from_slice(&[
            0x80,
            if both { 192 } else { 128 },
            if both { 10 } else { 5 },
        ]);
        timestamp(&mut pes, if both { 3 } else { 2 }, pts + 90000);
        if both {
            timestamp(&mut pes, 1, dts + 90000)
        }
        pes.extend_from_slice(data);
        self.push(
            out,
            if video { VIDEO } else { AUDIO },
            &pes,
            video.then_some(dts),
            key,
        );
    }
}

fn configuration<'a>(track: &'a Track<'_>, video: bool) -> io::Result<&'a [u8]> {
    let (codec, child, offset) = if video {
        (b"avc1", b"avcC", 86)
    } else {
        (b"mp4a", b"esds", 36)
    };
    let entry = track.entry;
    if track.scale == 0
        || entry.len() < offset
        || entry.len() > 256 * 1024
        || entry.get(4..8) != Some(codec)
        || entry[..4] != (entry.len() as u32).to_be_bytes()
    {
        return Err(invalid("unsupported transport sample description"));
    }
    let mut boxes = &entry[offset..];
    let mut found = None;
    while !boxes.is_empty() {
        let size = u32::from_be_bytes(
            boxes
                .get(..4)
                .ok_or_else(|| invalid("truncated sample entry"))?
                .try_into()
                .map_err(io::Error::other)?,
        ) as usize;
        if size < 8 || size > boxes.len() {
            return Err(invalid("invalid sample entry box size"));
        }
        if &boxes[4..8] == child && found.replace(&boxes[8..size]).is_some() {
            return Err(invalid("ambiguous sample entry"));
        }
        boxes = &boxes[size..];
    }
    found.ok_or_else(|| invalid("missing sample description"))
}

/// Packetize library HLS segments in decode-time order. Each call emits fresh
/// PAT/PMT tables and preserves continuity counters from earlier calls.
pub struct TsMuxer {
    writer: TsWriter,
    video: AvcPacketizer,
    audio: Option<AdtsConfig>,
    video_scale: u32,
    audio_scale: u32,
}

impl TsMuxer {
    pub fn new(video: &Track<'_>, audio: &Track<'_>) -> io::Result<Self> {
        Self::from_tracks(video, Some(audio))
    }

    pub fn video_only(video: &Track<'_>) -> io::Result<Self> {
        Self::from_tracks(video, None)
    }

    fn from_tracks(video: &Track<'_>, audio: Option<&Track<'_>>) -> io::Result<Self> {
        let avc = AvcPacketizer::parse(configuration(video, true)?).map_err(io::Error::other)?;
        let aac = audio
            .map(|a| AdtsConfig::parse(configuration(a, false)?).map_err(io::Error::other))
            .transpose()?;
        Ok(Self {
            writer: TsWriter {
                video_only: audio.is_none(),
                ..TsWriter::default()
            },
            video: avc,
            audio: aac,
            video_scale: video.scale,
            audio_scale: audio.map_or(video.scale, |a| a.scale),
        })
    }

    /// The input contains video access units followed by audio access units.
    /// The caller already rebased both tracks to a common presentation origin.
    pub fn fragment(
        &mut self,
        video: &[Sample],
        audio: &[Sample],
        data: Vec<u8>,
    ) -> io::Result<Vec<u8>> {
        if video.first().is_none_or(|s| !s.sync)
            || data.len() > MAX_SEGMENT
            || video.len() + audio.len() > 65536
        {
            return Err(invalid("invalid MPEG-TS segment"));
        }
        let mut vi = 0;
        let mut ai = video
            .iter()
            .try_fold(0usize, |n, s| n.checked_add(s.size as usize))
            .ok_or_else(|| invalid("segment length overflow"))?;
        let audio_start = ai;
        let mut v = video.iter().peekable();
        let mut a = audio.iter().peekable();
        let mut out = Vec::with_capacity(data.len());
        self.writer.last_tables = None;
        while v.peek().is_some() || a.peek().is_some() {
            let picture = match (v.peek(), a.peek()) {
                (Some(x), Some(y)) => {
                    u128::from(x.dts) * u128::from(self.audio_scale)
                        <= u128::from(y.dts) * u128::from(self.video_scale)
                }
                _ => v.peek().is_some(),
            };
            let (sample, pos, scale) = if picture {
                (v.next(), &mut vi, self.video_scale)
            } else {
                (a.next(), &mut ai, self.audio_scale)
            };
            let s = sample.ok_or_else(|| invalid("no transport sample"))?;
            let end = pos
                .checked_add(s.size as usize)
                .ok_or_else(|| invalid("sample offset overflow"))?;
            let payload = data
                .get(*pos..end)
                .filter(|v| !v.is_empty())
                .ok_or_else(|| invalid("truncated media"))?;
            *pos = end;
            let decode = i64::try_from(s.dts).map_err(io::Error::other)?;
            let presentation = decode
                .checked_add(i64::from(s.cts))
                .ok_or_else(|| invalid("timestamp overflow"))?;
            let dts = u64::try_from(timestamp_ticks(decode, scale)?).map_err(io::Error::other)?;
            let pts =
                u64::try_from(timestamp_ticks(presentation, scale)?).map_err(io::Error::other)?;
            let bytes = if picture {
                self.video.annex_b(payload, s.sync)
            } else {
                self.audio
                    .as_ref()
                    .ok_or_else(|| invalid("audio in video-only transport"))?
                    .adts(payload)
            }
            .map_err(io::Error::other)?;
            self.writer
                .write(&mut out, picture, s.sync, dts, pts, &bytes)?;
        }
        if vi != audio_start || ai != data.len() {
            return Err(invalid("unclaimed segment data"));
        }
        Ok(out)
    }
}
