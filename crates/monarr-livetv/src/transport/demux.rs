use super::*;
use rust_h264::nal::{parse_annex_b, parse_sps_info};
use std::io::Read;

#[derive(Default)]
struct Pes {
    pid: u16,
    sequence: Option<u8>,
    payload: Vec<u8>,
}

fn table(payload: &[u8], id: u8) -> Result<&[u8]> {
    let offset = 1 + usize::from(*payload.first().ok_or("missing pointer")?);
    let data = payload.get(offset..).ok_or("invalid table pointer")?;
    if data.len() < 12
        || data[0] != id
        || data[1] & 0xf0 != 0xb0
        || data[5] & 1 == 0
        || data[6..8] != [0, 0]
    {
        return Err("unsupported program table".into());
    }
    let len = 3 + usize::from(u16::from_be_bytes([data[1] & 15, data[2]]));
    let section = data.get(..len).ok_or("split program table")?;
    if len < 12 || crc(section) != 0 || !data[len..].iter().all(|b| *b == 0xff) {
        return Err("invalid program table".into());
    }
    Ok(&section[..len - 4])
}

fn pid(b: &[u8]) -> u16 {
    u16::from_be_bytes([b[0] & 31, b[1]])
}

fn elementary(data: &[u8]) -> Result<(u16, u16, AudioKind, Option<[u8; 3]>)> {
    let mut language = None;
    let mut kind = None;
    if data.len() < 12 || pid(&data[10..]) & 4095 != 0 {
        return Err("unsupported PMT descriptors".into());
    }
    let (mut video, mut audio) = (0, 0);
    let mut streams = &data[12..];
    while !streams.is_empty() {
        if streams.len() < 5 {
            return Err("short stream descriptor".into());
        }
        let id = pid(&streams[1..]);
        if !(16..8191).contains(&id) {
            return Err("reserved stream PID".into());
        }
        match streams[0] {
            0x1b if video == 0 => video = id,
            0x0f | 0x81 | 0x87 | 0x06 if audio == 0 => {
                audio = id;
                kind = match streams[0] {
                    0x0f => Some(AudioKind::Aac),
                    0x81 => Some(AudioKind::Ac3),
                    0x87 => Some(AudioKind::Eac3),
                    _ => None,
                };
            }
            _ => return Err("unmapped DVR stream".into()),
        }
        let len = usize::from(pid(&streams[3..]) & 4095);
        let mut descriptors = streams.get(5..5 + len).ok_or("short PMT")?;
        while !descriptors.is_empty() {
            if descriptors.len() < 2 || descriptors[0] == 9 {
                return Err("unsupported stream descriptor".into());
            }
            if matches!(descriptors[0], 0x6a | 0x7a) {
                let mode = if descriptors[0] == 0x6a {
                    AudioKind::Ac3
                } else {
                    AudioKind::Eac3
                };
                if id != audio || kind.replace(mode).is_some_and(|k| k != mode) {
                    return Err("inconsistent Dolby descriptor".into());
                }
            }
            if descriptors[0] == 10 {
                if id != audio
                    || descriptors[1] != 4
                    || language.is_some()
                    || descriptors.len() < 6
                    || !descriptors[2..5].iter().all(u8::is_ascii_lowercase)
                    || descriptors[5] != 0
                {
                    return Err("unsupported language descriptor".into());
                }
                language = Some(descriptors[2..5].try_into()?);
            }
            descriptors = descriptors
                .get(2 + descriptors[1] as usize..)
                .ok_or("invalid stream descriptor")?;
        }
        streams = &streams[5 + len..];
    }
    if video == 0 || audio == 0 || video == audio {
        return Err("expected one AVC and one audio stream".into());
    }
    Ok((video, audio, kind.ok_or("unknown audio codec")?, language))
}

fn timestamp(b: &[u8], tag: u8) -> Result<i64> {
    if b.len() < 5 || b[0] >> 4 != tag || b[0] & b[2] & b[4] & 1 != 1 {
        return Err("invalid PES timestamp".into());
    }
    Ok((i64::from((b[0] >> 1) & 7) << 30)
        | (i64::from(b[1]) << 22)
        | (i64::from(b[2] >> 1) << 15)
        | (i64::from(b[3]) << 7)
        | i64::from(b[4] >> 1))
}

fn avc(data: &[u8], program: &mut Program) -> Result<(Vec<u8>, bool)> {
    let mut start = 0;
    let mut first = true;
    let mut out = Vec::new();
    let (mut sps, mut pps, mut picture) = (None, None, None);
    let mut units = 0;
    while start < data.len() {
        let skip = if data[start..].starts_with(&[0, 0, 0, 1]) {
            4
        } else if data[start..].starts_with(&[0, 0, 1]) {
            3
        } else {
            return Err("invalid Annex B framing".into());
        };
        let body = &data[start + skip..];
        let next = body
            .windows(3)
            .position(|p| p == [0, 0, 1])
            .unwrap_or(body.len());
        let mut nal = &body[..next];
        while nal.last() == Some(&0) {
            nal = &nal[..nal.len() - 1];
        }
        units += 1;
        if nal.is_empty() || units > 2048 || nal[0] & 128 != 0 {
            return Err("invalid NAL unit".into());
        }
        let kind = nal[0] & 31;
        match kind {
            7 if sps.is_none() => sps = Some(nal),
            8 if pps.is_none() => pps = Some(nal),
            9 if first => {}
            6 | 12 | 1 | 5 => {
                if matches!(kind, 1 | 5) {
                    if nal.len() < 2
                        || (nal[1] & 128 != 0) != picture.is_none()
                        || picture.is_some_and(|prev| prev != kind)
                    {
                        return Err("multiple or partial pictures in PES".into());
                    }
                    picture = Some(kind);
                }
                out.extend_from_slice(&(nal.len() as u32).to_be_bytes());
                out.extend_from_slice(nal);
            }
            _ => return Err("unsupported AVC unit".into()),
        }
        first = false;
        start += skip + next;
    }
    if let (Some(s), Some(p)) = (sps, pps) {
        if s.len() < 4 || p.len() < 2 {
            return Err("incomplete parameter sets".into());
        }
        let mut header = vec![1, s[1], s[2], s[3], 255, 225];
        header.extend_from_slice(&u16::try_from(s.len())?.to_be_bytes());
        header.extend_from_slice(s);
        header.push(1);
        header.extend_from_slice(&u16::try_from(p.len())?.to_be_bytes());
        header.extend_from_slice(p);
        if let Some((expected, _, _)) = &program.video {
            if expected != &header {
                return Err("changed AVC parameters".into());
            }
        } else {
            let mut framed = vec![0, 0, 0, 1];
            framed.extend_from_slice(s);
            let nals = parse_annex_b(&framed);
            let info = parse_sps_info(nals.first().ok_or("invalid SPS")?)
                .map_err(|_| "invalid AVC format")?;
            if info.width == 0 || info.height == 0 || info.width > 8192 || info.height > 4320 {
                return Err("invalid dimensions".into());
            }
            program.video = Some((header, info.width as u16, info.height as u16));
        }
    } else if program.video.is_none() || sps.is_some() || pps.is_some() {
        return Err("missing AVC parameters".into());
    }
    let key = picture.ok_or("no picture in PES")? == 5;
    if program.video_samples == 0 && !key {
        return Err("recording does not begin on a keyframe".into());
    }
    Ok((out, key))
}

pub(super) type Sink<'a> = dyn FnMut(Option<Sound>, &mp4::PacketIn<'_>) -> Result<()> + 'a;
// PTS and DTS wrap every 2^33 ticks. Use the nearest clock epoch for
// each track, including B-picture presentation timestamps at a rollover.
fn unwrap_clock(value: i64, anchor: i64) -> i64 {
    let half = 1i64 << 32;
    anchor + (value - anchor + half).rem_euclid(half * 2) - half
}

fn consume(
    data: &[u8],
    kind: Option<AudioKind>,
    program: &mut Program,
    bounded: bool,
    sink: &mut Sink<'_>,
) -> Result<()> {
    let video = kind.is_none();
    if video && bounded && program.video_samples + program.audio_samples >= MAX_SAMPLES {
        return Err("DVR sample limit".into());
    }
    if data.len() < 14 || !data.starts_with(&[0, 0, 1]) || data[6] & 0xf0 != 128 || data[8] < 5 {
        return Err("invalid PES".into());
    }
    let declared = usize::from(u16::from_be_bytes([data[4], data[5]]));
    if !(video && declared == 0) && declared + 6 != data.len() {
        return Err("incomplete PES".into());
    }
    let tag = data[7] >> 6;
    if tag < 2 || tag == 3 && data[8] < 10 {
        return Err("missing PES timestamps".into());
    }
    let pts = timestamp(&data[9..], tag)?;
    let dts = if tag == 3 {
        timestamp(&data[14..], 1)?
    } else {
        pts
    };
    let bytes = data
        .get(9 + data[8] as usize..)
        .filter(|b| !b.is_empty())
        .ok_or("empty PES")?;
    if video {
        let (sample, key) = avc(bytes, program)?;
        if program.video_samples == 0 {
            program.video_start = if program.audio_samples == 0 {
                dts
            } else {
                unwrap_clock(dts, program.audio_start)
            };
        }
        let dts = unwrap_clock(dts, program.video_start + program.last_video);
        let pts = unwrap_clock(pts, dts) - program.video_start;
        let dts = dts - program.video_start;
        if pts < 0 || pts.abs_diff(dts) > 180000 {
            return Err("DVR presentation clock discontinuity".into());
        }
        if program.video_samples != 0 {
            let delta = dts - program.last_video;
            if !(1..=90000).contains(&delta) {
                return Err("DVR video clock discontinuity".into());
            }
            program.video_delta = delta as u32;
        }
        program.last_video = dts;
        program.last_presentation = program.last_presentation.max(pts);
        program.video_samples += 1;
        sink(
            None,
            &mp4::PacketIn {
                data: &sample,
                pts,
                dts,
                duration: None,
                sync: key,
            },
        )?;
    } else {
        let kind = kind.ok_or("missing audio codec")?;
        if pts != dts {
            return Err("inconsistent audio clock".into());
        }
        if program.audio_samples == 0 {
            program.audio_start = if program.video_samples == 0 {
                pts
            } else {
                unwrap_clock(pts, program.video_start)
            };
        }
        let mut frames = bytes;
        while !frames.is_empty() {
            if bounded && program.video_samples + program.audio_samples >= MAX_SAMPLES {
                return Err("DVR sample limit".into());
            }
            let (sound, raw, len) = Sound::frame(kind, frames)?;
            if program.audio.replace(sound).is_some_and(|old| old != sound) {
                return Err("changed audio configuration".into());
            }
            let n = program.audio_samples * sound.samples();
            let expected = program.audio_start + ticks(n, sound.rate());
            if frames.len() == bytes.len() && unwrap_clock(pts, expected).abs_diff(expected) > 2 {
                return Err("DVR audio clock discontinuity".into());
            }
            sink(
                Some(sound),
                &mp4::PacketIn {
                    data: raw,
                    pts: n as i64,
                    dts: n as i64,
                    duration: Some(sound.samples()),
                    sync: true,
                },
            )?;
            program.audio_samples += 1;
            frames = &frames[len..];
        }
    }
    Ok(())
}

// Live viewers can join mid-GOP. Ignore partial lead-in before the first IDR.
// Offline conversion must preserve every complete picture instead.
fn has_idr(bytes: &[u8]) -> bool {
    bytes
        .windows(4)
        .any(|w| w[..3] == [0, 0, 1] && w[3] & 31 == 5)
}

#[derive(Default)]
pub(super) struct Decoder {
    pub(super) program: Program,
    video: Pes,
    audio: Pes,
    pmt: u16,
    kind: Option<AudioKind>,
    count: u64,
    live: bool,
    idr: bool,
}

impl Decoder {
    pub(super) fn live() -> Self {
        Self {
            live: true,
            ..Self::default()
        }
    }
    pub(super) fn push(&mut self, packet: &[u8; 188], sink: &mut Sink<'_>) -> Result<()> {
        let Self {
            program,
            video,
            audio,
            pmt,
            kind,
            count,
            live,
            idr,
        } = self;
        *count += 1;
        if *count > 16384 && video.pid == 0 {
            return Err("DVR packet limit".into());
        }
        if packet[0] != 0x47 || packet[1] & 0x80 != 0 || packet[3] & 0xc0 != 0 {
            return Err("damaged or scrambled transport".into());
        }
        let id = pid(&packet[1..]);
        let mode = (packet[3] >> 4) & 3;
        if mode == 0 || mode == 2 && packet[4] != 183 {
            return Err("invalid transport framing".into());
        }
        if mode & 2 != 0
            && packet[4] != 0
            && packet[5] & 0x80 != 0
            && ((id == video.pid && video.sequence.is_some())
                || (id == audio.pid && audio.sequence.is_some()))
        {
            return Err("transport discontinuity".into());
        }
        if id == 8191 || mode == 2 {
            return Ok(());
        }
        let start = packet[1] & 0x40 != 0;
        let pos = if mode == 3 { 5 + packet[4] as usize } else { 4 };
        let data = packet
            .get(pos..)
            .filter(|d| !d.is_empty())
            .ok_or("invalid adaptation field")?;
        if id == 0 {
            if !start {
                return Err("split PAT".into());
            }
            let pat = table(data, 0)?;
            if pat.len() != 12 || pat[8..10] == [0, 0] {
                return Err("expected single program".into());
            }
            let candidate = pid(&pat[10..]);
            if !(16..8191).contains(&candidate) || *pmt != 0 && candidate != *pmt {
                return Err("changed program".into());
            }
            *pmt = candidate;
        } else if id == *pmt {
            if !start {
                return Err("split PMT".into());
            }
            let (v, a, codec, language) = elementary(table(data, 2)?)?;
            if *pmt == v
                || *pmt == a
                || video.pid != 0
                    && (video.pid != v
                        || audio.pid != a
                        || *kind != Some(codec)
                        || program.language != language)
            {
                return Err("changed stream map".into());
            }
            *kind = Some(codec);
            program.language = language;
            video.pid = v;
            audio.pid = a;
        } else if id == video.pid || id == audio.pid {
            let is_video = id == video.pid;
            let synced = !*live || program.video_samples > 0 || *idr;
            let pes = if is_video { video } else { audio };
            let counter = packet[3] & 15;
            if pes
                .sequence
                .replace(counter)
                .is_some_and(|old| (old + 1) & 15 != counter)
            {
                return Err("missing transport packet".into());
            }
            if start && !pes.payload.is_empty() {
                if synced {
                    consume(
                        &pes.payload,
                        if is_video { None } else { *kind },
                        program,
                        !*live,
                        sink,
                    )?;
                }
                pes.payload.clear();
            }
            if !start && pes.payload.is_empty() {
                return Ok(());
            }
            if pes.payload.len() + data.len() > MAX_ACCESS {
                return Err("PES limit".into());
            }
            if is_video && *live && program.video_samples == 0 {
                if start {
                    *idr = false;
                }
                let at = pes.payload.len().saturating_sub(3);
                pes.payload.extend_from_slice(data);
                *idr |= has_idr(&pes.payload[at..]);
            } else {
                pes.payload.extend_from_slice(data);
            }
        }
        Ok(())
    }
    pub(super) fn finish(&mut self, sink: &mut Sink<'_>) -> Result<()> {
        consume(
            &self.video.payload,
            None,
            &mut self.program,
            !self.live,
            sink,
        )?;
        consume(
            &self.audio.payload,
            self.kind,
            &mut self.program,
            !self.live,
            sink,
        )?;
        if self.program.video_samples < 2 || self.program.audio_samples == 0 {
            return Err("insufficient DVR samples".into());
        }
        Ok(())
    }
}

pub(super) fn scan(
    reader: &mut impl Read,
    cancelled: &impl Fn() -> bool,
    mut sink: impl FnMut(Option<Sound>, &mp4::PacketIn<'_>) -> Result<()>,
) -> Result<Program> {
    let mut decoder = Decoder::default();
    let mut packet = [0u8; 188];
    while reader.read(&mut packet[..1])? != 0 {
        if cancelled() {
            return Err("DVR remux cancelled".into());
        }
        reader.read_exact(&mut packet[1..])?;
        decoder.push(&packet, &mut sink)?;
    }
    decoder.finish(&mut sink)?;
    Ok(decoder.program)
}

#[cfg(test)]
#[test]
fn native_transport_two_hour_clocks() -> Result<()> {
    use monarr_probe::transport::{timestamp_ticks, TsWriter};

    // 44.1 kHz AAC and 24000/1001 fps both have fractional TS ticks per
    // access unit. Cover every boundary in two hours without buffering media.
    for (rate, step, video) in [(44_100, 1024, false), (24_000, 1001, true)] {
        let scale = i64::from(rate);
        let mut writer = TsWriter::default();
        let mut total_us = 0;
        let mut total_ticks = 0;
        let mut previous = 0;
        let mut previous_us = 0;
        let end = 7200 * scale;
        for i in 1..=(end + step - 1) / step {
            let at = (i * step).min(end);
            let tick = timestamp_ticks(at, rate)?;
            let us = micros(0, at, rate);
            assert!((tick * scale - at * 90_000).abs() * 2 <= scale);
            assert!((us * scale - at * 1_000_000).abs() * 2 <= scale);
            assert_eq!(ticks(at as u64, rate), tick);
            total_ticks += tick - previous;
            total_us += us - previous_us;
            previous = tick;
            previous_us = us;
            if i % 4096 == 0 || at == end {
                // Check the actual PES writer and parser across a 33-bit
                // timestamp rollover halfway through the simulated film.
                let at = ((1i64 << 33) - 3600 * 90_000 + tick) as u64;
                let mut out = vec![];
                writer.write(&mut out, video, false, at, at, &[1])?;
                let packet = out.as_chunks::<188>().0.last().unwrap();
                let pes = &packet[5 + packet[4] as usize..];
                let pts = timestamp(&pes[9..], 2)?;
                assert_eq!(unwrap_clock(pts, at as i64), at as i64 + 90_000);
            }
        }
        assert_eq!(total_ticks, 648_000_000);
        assert_eq!(total_us, 7_200_000_000);
    }
    Ok(())
}
