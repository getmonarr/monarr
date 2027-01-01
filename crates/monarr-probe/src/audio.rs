//! Streaming audio conversion on the same verified descriptor used by playback.
//! A seek decodes a short preroll, then advances on the source sample clock.
//! AAC is emitted as raw access units for MP4, without ADTS headers.
use std::{collections::VecDeque, fs::File, iter::Peekable};

use anyhow::{bail, ensure, Context, Result};
use containr::{CodecConfig, Track, TrackKind};
use oxideav_aac::encoder::{EncoderConfig, StreamEncoder};
use oxideav_core::{CodecId, CodecParameters, Decoder, Frame, Packet, TimeBase};

use crate::input::{Input, Packets};

mod matroska;

const HOP: usize = 1024;
const MAX_AUDIO_PACKET: u32 = 1024 * 1024;

/// Mono/stereo MP4 Opus has one version-zero dOps box, no gain and no
/// channel map. Its input frequency describes the encoder, not the clock.
/// The edit list handles priming. Do not subtract this count twice.
pub(crate) fn mp4_opus_pre_skip(track: &Track, channels: u32) -> Result<u16> {
    let Some(CodecConfig::Opus(head)) = track.codec_config() else {
        bail!("missing Opus configuration")
    };
    ensure!(
        track.codec().is_some_and(|id| id.0 == *b"Opus")
            && track.sample_entries.len() == 1
            && track.audio().is_some_and(|a| a.channels == channels)
            && (1..=2).contains(&channels)
            && head.len() == 11
            && head[0] == 0
            && u32::from(head[1]) == channels
            && head[8..] == [0, 0, 0],
        "unsupported MP4 Opus version, mapping or gain"
    );
    Ok(u16::from_be_bytes([head[2], head[3]]))
}

fn aac_config(t: &Track) -> Option<&[u8]> {
    if let Some(m) = t.matroska.as_ref() {
        return m.codec_private.as_deref();
    }
    let CodecConfig::Esds(esds) = t.codec_config()? else {
        return None;
    };
    let (es, _) = crate::mp4::descriptor(esds.get(4..)?, 3)?;
    if es.get(2)? & 0xe0 != 0 {
        return None;
    }
    let (decoder, _) = crate::mp4::descriptor(es.get(3..)?, 4)?;
    if *decoder.first()? != 0x40 {
        return None;
    }
    Some(crate::mp4::descriptor(decoder.get(13..)?, 5)?.0)
}

#[derive(Clone, Copy)]
enum Layout {
    Dolby,
    Aac,
    Dts,
    Opus,
    Matroska,
}

enum Backend {
    Audio(Box<dyn Decoder>),
    Matroska {
        decoder: matroska::BlockDecoder,
        pending: Option<(i64, Vec<i16>)>,
    },
    Opus {
        decoder: Box<opus1::OpusDecoder>,
        pending: Option<(i64, Vec<i16>)>,
    },
}

pub(crate) struct AudioDecoder {
    inner: Backend,
    layout: Layout,
    pub(crate) rate: u32,
    dts_mode: Option<u8>,
    pub(crate) frames: u64,
    pub(crate) samples: u64,
}

fn has_dts_core_sync(bytes: &[u8]) -> bool {
    bytes.len() >= 4
        && matches!(
            &bytes[..4],
            [0x7f, 0xfe, 0x80, 0x01]
                | [0xfe, 0x7f, 0x01, 0x80]
                | [0x1f, 0xff, 0xe8, 0x00]
                | [0xff, 0x1f, 0x00, 0xe8]
        )
}

pub(crate) fn downmix_interleaved_i16_to_stereo(plane: &[u8], n: usize) -> Result<Vec<i16>> {
    ensure!(
        n > 0 && plane.len().is_multiple_of(2 * n),
        "bad interleaved PCM"
    );
    let ch = plane.len() / (2 * n);
    ensure!((1..=8).contains(&ch), "unsupported channel layout");
    let mut stereo = Vec::with_capacity(n * 2);
    for s in plane.chunks_exact(ch * 2) {
        let get = |i: usize| f64::from(i16::from_le_bytes([s[2 * i], s[2 * i + 1]]));
        let (l, r) = match ch {
            1 => (get(0), get(0)),
            2 => (get(0), get(1)),
            3 => mix(get(0), get(1), get(2), 0., 0.),
            4 => mix(get(0), get(1), get(2), get(3), get(3)),
            5 => mix(get(0), get(1), get(2), get(3), get(4)),
            6 => mix(get(0), get(1), get(2), get(4), get(5)),
            7 => mix(
                get(0),
                get(1),
                get(2),
                get(5) + 0.5 * get(4),
                get(6) + 0.5 * get(4),
            ),
            8 => mix(get(0), get(1), get(2), get(4) + get(6), get(5) + get(7)),
            _ => bail!("unsupported surround layout"),
        };
        stereo.extend_from_slice(&[l.round() as i16, r.round() as i16]);
    }
    Ok(stereo)
}

impl AudioDecoder {
    fn dolby(rate: u32) -> Result<Self> {
        let mut params = CodecParameters::audio(CodecId::new("ac3"));
        // Request all channels in WAVE order. A pre-normalized stereo
        // downmix would unnecessarily attenuate centre-channel dialogue.
        params.sample_rate = Some(rate);
        let inner = Backend::Audio(oxideav_ac3::decoder::make_decoder_with_drc(
            &params,
            oxideav_ac3::DrcSettings::partial(0.0, 0.0),
        )?);
        Ok(Self {
            inner,
            layout: Layout::Dolby,
            rate,
            dts_mode: None,
            frames: 0,
            samples: 0,
        })
    }

    pub(crate) fn new(track: &Track) -> Result<Self> {
        let (rate, channels) = if let Some(m) = &track.matroska {
            let a = m.audio.as_ref().context("missing audio parameters")?;
            (
                a.output_sampling_frequency.unwrap_or(a.sampling_frequency) as u32,
                u16::try_from(a.channels)?,
            )
        } else {
            let a = track.audio().context("missing audio description")?;
            (a.sample_rate, u16::try_from(a.channels)?)
        };
        ensure!(
            (8000..=96000).contains(&rate) && (1..=8).contains(&channels),
            "unsupported audio parameters"
        );
        let (codec, layout) = match (track.codec_id(), track.codec().map(|c| c.0).as_ref()) {
            (Some("A_AC3"), _) | (_, Some(b"ac-3")) => ("ac3", Layout::Dolby),
            (Some("A_EAC3"), _) | (_, Some(b"ec-3")) => ("eac3", Layout::Dolby),
            (Some("A_DTS"), _) | (_, Some(b"dtsc" | b"dtsh" | b"dtsl" | b"dtse")) => {
                ("dts", Layout::Dts)
            }
            (Some("A_AAC" | "A_AAC/MPEG4/LC"), _) | (_, Some(b"mp4a")) => ("aac", Layout::Aac),
            (Some("A_OPUS"), _) | (_, Some(b"Opus")) => ("opus", Layout::Opus),
            (Some("A_FLAC" | "A_MPEG/L3" | "A_PCM/INT/LIT"), _) => ("matroska", Layout::Matroska),
            _ => bail!("unsupported audio codec"),
        };
        // The input sampling frequency recorded by an Opus muxer can
        // describe the microphone. Pre-skip, decoder output and discard
        // padding here always count samples on the 48 kHz Opus clock.
        let rate = if matches!(layout, Layout::Opus) {
            48_000
        } else {
            rate
        };
        let mut params = CodecParameters::audio(CodecId::new(codec));
        params.sample_rate = Some(rate);
        let inner = match layout {
            Layout::Matroska => Backend::Matroska {
                decoder: matroska::BlockDecoder::new(track, rate, channels)?,
                pending: None,
            },
            Layout::Dolby => return Self::dolby(rate),
            Layout::Aac => {
                let asc = aac_config(track).context("AAC configuration missing")?;
                ensure!(
                    (2..=256).contains(&asc.len()) && asc[0] >> 3 == 2,
                    "expected AAC-LC"
                );
                params.extradata = asc.to_vec();
                params.channels = Some(channels);
                Backend::Audio(oxideav_aac::codec_decoder::make_decoder(&params)?)
            }
            Layout::Dts => Backend::Audio(oxideav_dts::make_decoder(&params)?),
            Layout::Opus => {
                ensure!(channels <= 2, "unsupported Opus layout");
                if let Some(m) = &track.matroska {
                    let header = m.codec_private.as_deref().context("missing OpusHead")?;
                    ensure!(
                        header.len() == 19
                            && header.starts_with(b"OpusHead")
                            && header[18] == 0
                            && header[16..18] == [0, 0]
                            && u16::from(header[9]) == channels,
                        "unsupported Opus mapping or gain"
                    );
                } else {
                    mp4_opus_pre_skip(track, u32::from(channels))?;
                }
                Backend::Opus {
                    decoder: Box::new(opus1::OpusDecoder::new(
                        opus1::SampleRate::Hz48000,
                        opus1::Channels::Stereo,
                    )?),
                    pending: None,
                }
            }
        };
        Ok(Self {
            inner,
            layout,
            rate,
            dts_mode: None,
            frames: 0,
            samples: 0,
        })
    }

    pub(crate) fn send(&mut self, mut bytes: Vec<u8>, pts: i64) -> Result<()> {
        ensure!(
            !bytes.is_empty() && bytes.len() <= MAX_AUDIO_PACKET as usize,
            "invalid audio packet size"
        );
        match self.layout {
            Layout::Dolby => {
                // Broadcast decoders may conceal damaged frames with silence.
                // File verification must reject every failed CRC first.
                let mut data = bytes.as_slice();
                while !data.is_empty() {
                    let crc = oxideav_ac3::decoder::verify_packet_crc(data)?;
                    ensure!(
                        crc.crc1_ok != Some(false) && crc.crc2_ok == Some(true),
                        "Dolby checksum failed"
                    );
                    let size = if data[5] >> 3 <= 10 {
                        let info = oxideav_ac3::syncinfo::parse(data)?;
                        ensure!(info.sample_rate == self.rate, "AC-3 sample rate changed");
                        info.frame_length as usize
                    } else {
                        let rate = [48000, 44100, 32000, 0][usize::from(data[4] >> 6)];
                        ensure!(rate == self.rate, "unsupported E-AC-3 sample rate");
                        2 * (1 + (usize::from(u16::from_be_bytes([data[2], data[3]])) & 2047))
                    };
                    ensure!(size >= 6 && size <= data.len(), "bad Dolby frame length");
                    data = &data[size..];
                }
            }
            Layout::Dts => {
                ensure!(has_dts_core_sync(&bytes), "missing DTS core sync word");
                let header = oxideav_dts::parse_frame_header(&bytes)?;
                let core_size = usize::from(header.frame_size_bytes);
                ensure!(
                    header.sample_rate_hz() == Some(self.rate)
                        && core_size >= 96
                        && bytes.len() >= core_size,
                    "unsupported DTS extension or sample rate"
                );
                // Extract the embedded Coherent Acoustics core from DTS-HD MA / HRA frames.
                if bytes.len() > core_size {
                    bytes.truncate(core_size);
                }
                ensure!(matches!(header.amode, 0..=9), "unsupported DTS layout");
                self.dts_mode = Some(header.amode);
            }
            Layout::Aac | Layout::Opus | Layout::Matroska => {}
        }
        match &mut self.inner {
            Backend::Audio(decoder) => decoder.send_packet(
                &Packet::new(0, TimeBase::new(1, i64::from(self.rate)), bytes).with_pts(pts),
            )?,
            Backend::Matroska { decoder, pending } => {
                ensure!(pending.is_none(), "undrained Matroska audio block");
                *pending = Some((pts, decoder.decode(bytes)?));
            }
            Backend::Opus { decoder, pending } => {
                // 120 ms is the maximum duration of one Opus packet.
                let mut pcm = vec![0; 5760 * 2];
                let count = decoder.decode_i16(&bytes, 5760, &mut pcm)?;
                ensure!(count > 0 && pending.is_none(), "invalid Opus packet");
                pcm.truncate(2 * count);
                *pending = Some((pts, pcm));
            }
        }
        Ok(())
    }

    pub(crate) fn finish(&mut self) -> Result<()> {
        if let Backend::Audio(decoder) = &mut self.inner {
            decoder.flush()?;
        }
        Ok(())
    }

    fn codec_frame(decoder: &mut dyn Decoder) -> Result<Option<oxideav_core::AudioFrame>> {
        let frame = match decoder.receive_frame() {
            Ok(Frame::Audio(frame)) => frame,
            Ok(_) => bail!("expected decoded audio"),
            Err(oxideav_core::Error::NeedMore | oxideav_core::Error::Eof) => return Ok(None),
            Err(e) => return Err(e.into()),
        };
        ensure!((1..=16384).contains(&frame.samples), "invalid PCM block");
        Ok(Some(frame))
    }

    /// Full-channel PCM for a listening receipt. Do not mix, normalize, or
    /// omit the low-frequency channel, even if a channel is nearly silent.
    pub(crate) fn receive_original_s32(&mut self, channels: u32) -> Result<Option<(i64, Vec<u8>)>> {
        let Backend::Audio(decoder) = &mut self.inner else {
            bail!("expected a Dolby or DTS decoder")
        };
        let Some(frame) = Self::codec_frame(decoder.as_mut())? else {
            return Ok(None);
        };
        ensure!(matches!(channels, 1 | 2 | 6), "unsupported channel layout");
        let n = frame.samples as usize;
        let mut pcm = Vec::with_capacity(n * channels as usize * 4);
        match self.layout {
            Layout::Dolby => {
                let [plane] = frame.data.as_slice() else {
                    bail!("expected interleaved Dolby PCM")
                };
                ensure!(
                    plane.len() == n * channels as usize * 2,
                    "Dolby channel mismatch"
                );
                for &pair in plane.as_chunks::<2>().0 {
                    let sample = i32::from(i16::from_le_bytes(pair)) << 16;
                    pcm.extend_from_slice(&sample.to_le_bytes());
                }
            }
            Layout::Dts => {
                // DTS core 5.1 is C, L, R, Ls, Rs, LFE. Restore WAVE order.
                let order: &[usize] = match (self.dts_mode, channels) {
                    (Some(0), 1) => &[0],
                    (Some(2), 2) => &[0, 1],
                    (Some(9), 6) => &[1, 2, 0, 5, 3, 4],
                    _ => bail!("unsupported DTS channel order"),
                };
                ensure!(
                    frame.data.len() == order.len() && frame.data.iter().all(|p| p.len() == 4 * n),
                    "DTS channel mismatch"
                );
                for i in 0..n {
                    for &channel in order {
                        pcm.extend_from_slice(&frame.data[channel][4 * i..4 * i + 4]);
                    }
                }
            }
            _ => bail!("unsupported full-channel decoder"),
        }
        Ok(Some((frame.pts.context("missing decoded timestamp")?, pcm)))
    }

    /// Every output block is interleaved stereo signed 16-bit PCM.
    pub(crate) fn receive(&mut self) -> Result<Option<(i64, Vec<i16>)>> {
        let decoder = match &mut self.inner {
            Backend::Audio(decoder) => decoder,
            Backend::Opus { pending, .. } | Backend::Matroska { pending, .. } => {
                if let Some((_, pcm)) = pending {
                    self.frames += 1;
                    self.samples += (pcm.len() / 2) as u64;
                }
                return Ok(pending.take());
            }
        };
        let Some(audio) = Self::codec_frame(decoder.as_mut())? else {
            return Ok(None);
        };
        let n = audio.samples as usize;
        let mut stereo = Vec::with_capacity(n * 2);
        if let Some(mode) = self.dts_mode {
            ensure!(
                (1..=8).contains(&audio.data.len()) && audio.data.iter().all(|p| p.len() == 4 * n),
                "bad DTS channel planes"
            );
            for i in 0..n {
                let get = |ch: usize| -> f64 {
                    audio.data.get(ch).map_or(0.0, |p| {
                        let bytes = &p[4 * i..4 * i + 4];
                        f64::from(i32::from_le_bytes([bytes[0], bytes[1], bytes[2], bytes[3]]))
                            / 65536.0
                    })
                };
                // DTS core stores the centre first and LFE last.
                let (l, r) = match mode {
                    0 => (get(0), get(0)),
                    1..=4 => (get(0), get(1)),
                    5 => mix(get(1), get(2), get(0), 0., 0.),
                    6 => mix(get(0), get(1), 0., get(2), get(2)),
                    7 => mix(get(1), get(2), get(0), get(3), get(3)),
                    8 => mix(get(0), get(1), 0., get(2), get(3)),
                    _ => mix(get(1), get(2), get(0), get(3), get(4)),
                };
                stereo.extend_from_slice(&[l.round() as i16, r.round() as i16]);
            }
        } else {
            let [plane] = audio.data.as_slice() else {
                bail!("expected interleaved PCM")
            };
            stereo = downmix_interleaved_i16_to_stereo(plane, n)?;
        }
        self.frames += 1;
        self.samples += u64::from(audio.samples);
        Ok(Some((
            audio.pts.context("missing decoded timestamp")?,
            stereo,
        )))
    }
}

fn mix(l: f64, r: f64, c: f64, ls: f64, rs: f64) -> (f64, f64) {
    const G: f64 = std::f64::consts::FRAC_1_SQRT_2;
    let (a, b) = (l + G * (c + ls), r + G * (c + rs));
    // Keep dialogue at -3 dB, attenuating linked channels only at peaks
    // that would overflow the signed PCM input of the encoder.
    let scale = (a.abs().max(b.abs()) / 32767.).max(1.);
    (a / scale, b / scale)
}

pub(crate) struct Stereo {
    input: Input,
    packets: Peekable<Packets>,
    decoder: AudioDecoder,
    timebase: containr::Timebase,
    position: i64,
    origin: i64,
    end: Option<i64>,
    drained: bool,
    lace_pts: Option<i64>,
    trim_tail: usize,
    first_pts: i64,
    packet_index: u64,
    timestamp_slop: u64,
    started: bool,
}

impl Stereo {
    pub(crate) fn open(file: File, ordinal: usize, start_secs: f64) -> Result<Self> {
        ensure!(
            start_secs.is_finite() && (0.0..=604800.).contains(&start_secs),
            "invalid audio seek"
        );
        let input = Input::open(file)?;
        let t = input
            .tracks()
            .iter()
            .filter(|t| t.kind == TrackKind::Audio)
            .nth(ordinal)
            .context("no such audio track")?;
        let decoder = AudioDecoder::new(t)?;
        let rate = i64::from(decoder.rate);
        let mut packets = input.packets(t.id)?.peekable();
        let timebase = t.timebase;
        let position = (start_secs * rate as f64).round() as i64;
        // A coarse Matroska block clock can put successive boundaries on
        // opposite sides of a sample. Exact sample clocks need no tolerance.
        let timestamp_slop = if t.matroska.is_some() {
            (u64::from(timebase.num) * u64::from(decoder.rate))
                .div_ceil(u64::from(timebase.den))
                .min(u64::from(decoder.rate) / 1000 + 1)
        } else {
            0
        };
        let (origin, end) = match t.edit_list.entries.as_slice() {
            [] => {
                let delay = t.matroska.as_ref().map_or(0, |m| m.codec_delay);
                (
                    i64::try_from(
                        (u128::from(delay) * rate as u128 + 500_000_000) / 1_000_000_000,
                    )?,
                    None,
                )
            }
            [edit]
                if edit.media_time >= 0
                    && edit.media_rate == 65536
                    && t.edit_list.movie_timescale != 0 =>
            {
                (
                    sample_index(timebase, edit.media_time, rate)?,
                    Some(sample_index(
                        containr::Timebase::from_timescale(t.edit_list.movie_timescale),
                        i64::try_from(edit.segment_duration)?,
                        rate,
                    )?),
                )
            }
            _ => bail!("unsupported audio edit list"),
        };
        let first = packets
            .peek()
            .and_then(|p| p.as_ref().ok())
            .context("missing initial audio sample")?;
        let first_pts = sample_index(timebase, first.pts, rate)?
            .checked_sub(origin)
            .context("invalid audio start")?;
        // Preroll covers a full overlap window and the codec's synthesis state.
        let preroll = position.checked_add(origin).context("invalid audio edit")? - rate / 2;
        while let Some(Ok(p)) = packets.peek() {
            if sample_index(timebase, p.pts, rate)? >= preroll {
                break;
            }
            packets.next();
        }
        ensure!(packets.peek().is_some(), "empty audio range");
        Ok(Self {
            input,
            packets,
            decoder,
            timebase,
            position,
            origin,
            end,
            drained: false,
            lace_pts: None,
            trim_tail: 0,
            first_pts,
            packet_index: 0,
            timestamp_slop,
            started: false,
        })
    }

    pub(crate) fn sample_rate(&self) -> u32 {
        self.decoder.rate
    }

    pub(crate) fn next(&mut self) -> Result<Option<Vec<i16>>> {
        let rate = i64::from(self.decoder.rate);
        loop {
            if self.end.is_some_and(|end| self.position >= end) {
                return Ok(None);
            }
            if let Some((pts, mut pcm)) = self.decoder.receive()? {
                // Fixed-duration packets written to a millisecond clock can
                // round up or down. Anchor seeks to the initial sample clock
                // whenever this also agrees with the recorded timestamp.
                let expected = i64::try_from(self.packet_index)?
                    .checked_mul((pcm.len() / 2) as i64)
                    .and_then(|n| n.checked_add(self.first_pts))
                    .context("audio clock overflow")?;
                let pts = if pts.abs_diff(expected) <= self.timestamp_slop {
                    expected
                } else {
                    pts
                };
                if self.trim_tail > 0 {
                    ensure!(self.trim_tail <= pcm.len(), "invalid discard padding");
                    pcm.truncate(pcm.len() - self.trim_tail);
                    self.trim_tail = 0;
                }
                let mut gap = pts
                    .checked_sub(self.position)
                    .context("invalid audio timestamp")?;
                // Matroska typically rounds each timestamp to a millisecond.
                // Do not insert or delete samples for that rounding jitter.
                if self.started && gap.unsigned_abs() <= self.timestamp_slop {
                    gap = 0;
                }
                ensure!(gap <= rate * 5, "discontinuous audio");
                if gap < 0 {
                    if gap.unsigned_abs() >= (pcm.len() / 2) as u64 {
                        continue;
                    }
                    pcm.drain(..(-gap as usize) * 2);
                } else if gap > 0 {
                    pcm.splice(..0, std::iter::repeat_n(0, gap as usize * 2));
                }
                if let Some(end) = self.end {
                    pcm.truncate(((end - self.position) as usize).saturating_mul(2));
                }
                self.position = self
                    .position
                    .checked_add((pcm.len() / 2) as i64)
                    .context("audio timestamp overflow")?;
                self.started = true;
                return Ok(Some(pcm));
            }
            if self.drained {
                return Ok(None);
            }
            let Some(p) = self.packets.next().transpose()? else {
                self.decoder.finish()?;
                self.drained = true;
                continue;
            };
            self.packet_index = p.index;
            ensure!(p.size <= MAX_AUDIO_PACKET, "oversized audio");
            let pts = sample_index(self.timebase, p.pts, rate)?
                .checked_sub(self.origin)
                .context("audio timestamp overflow")?;
            let pts = if p.lace.is_some_and(|l| l.index != 0) && self.lace_pts == Some(pts) {
                self.position
            } else {
                self.lace_pts = Some(pts);
                pts
            };
            if let Some(trim) = p.discard_padding {
                ensure!(
                    (0..=120_000_000).contains(&trim)
                        && matches!(self.decoder.layout, Layout::Opus | Layout::Matroska),
                    "unsupported audio discard padding"
                );
                self.trim_tail = ((trim * rate + 500_000_000) / 1_000_000_000) as usize * 2;
            }
            self.decoder.send(self.input.read(&p)?, pts)?;
        }
    }
}

fn sample_index(tb: containr::Timebase, ticks: i64, rate: i64) -> Result<i64> {
    crate::clock::rescale(ticks, tb, u32::try_from(rate)?)
}

// The first 1024 samples prime the filterbank. The final access unit drains
// the overlap window, including a zero-padded tail when necessary.
struct Aac {
    encoder: StreamEncoder,
    rate: u32,
    asc: Vec<u8>,
    pcm: VecDeque<i16>,
    primed: bool,
    done: bool,
}

impl Aac {
    fn new(rate: u32) -> Result<Self> {
        let encoder = StreamEncoder::new(EncoderConfig::new(rate, 2, 192_000.min(rate * 5)))?;
        let asc = encoder.audio_specific_config()?;
        Ok(Self {
            encoder,
            rate,
            asc,
            pcm: VecDeque::new(),
            primed: false,
            done: false,
        })
    }

    fn pull(&mut self, finish: bool) -> Result<Option<Vec<u8>>> {
        while !self.done && (self.pcm.len() >= 2 * HOP || finish) {
            if self.pcm.is_empty() {
                self.done = true;
                ensure!(self.primed, "empty decoded audio");
                return Ok(Some(self.encoder.finish_access_unit()?));
            }
            let mut block = [0i16; 2 * HOP];
            let count = self.pcm.len().min(block.len());
            for (dest, sample) in block.iter_mut().zip(self.pcm.drain(..count)) {
                *dest = sample;
            }
            let encoded = self.encoder.encode_access_unit(&block)?;
            if self.primed {
                return Ok(Some(encoded));
            }
            self.primed = true;
        }
        Ok(None)
    }

    fn adts(&self, unit: &[u8]) -> Result<Vec<u8>> {
        use oxideav_aac::adts::{AdtsHeader, ADTS_SAMPLE_RATES_HZ};
        let index = ADTS_SAMPLE_RATES_HZ
            .iter()
            .position(|&r| r == self.rate)
            .context("unsupported AAC rate")?;
        let header = AdtsHeader {
            mpeg_version_mpeg2: false,
            protection_absent: true,
            profile: 1,
            sampling_frequency_index: index as u8,
            channel_configuration: 2,
            aac_frame_length: u16::try_from(7 + unit.len())?,
            adts_buffer_fullness: 0x7ff,
            number_of_raw_data_blocks_in_frame: 1,
        };
        let mut bytes = Vec::with_capacity(unit.len() + 7);
        bytes.extend_from_slice(&header.write()?);
        bytes.extend_from_slice(unit);
        Ok(bytes)
    }
}

/// A pull-based AAC-LC encoder for MP4 and HLS. At most one decoded input
/// block, a bounded gap, one access unit and the overlap state are buffered.
pub struct AudioEncoder {
    source: Stereo,
    aac: Aac,
}

impl AudioEncoder {
    pub fn open(file: File, audio_ordinal: usize, start_secs: f64) -> Result<Self> {
        let source = Stereo::open(file, audio_ordinal, start_secs)?;
        let aac = Aac::new(source.sample_rate())?;
        Ok(Self { source, aac })
    }

    pub fn sample_rate(&self) -> u32 {
        self.aac.rate
    }
    pub fn channels(&self) -> u16 {
        2
    }
    pub fn audio_specific_config(&self) -> &[u8] {
        &self.aac.asc
    }

    /// Export AAC-LC with a self-describing ADTS header for each access unit.
    pub fn write_adts(&mut self, mut dest: impl std::io::Write) -> Result<u64> {
        let mut count = 0;
        while let Some(unit) = self.next_packet()? {
            dest.write_all(&self.aac.adts(&unit)?)?;
            count += 1;
        }
        dest.flush()?;
        Ok(count)
    }

    pub fn next_packet(&mut self) -> Result<Option<Vec<u8>>> {
        while !self.aac.done {
            if let Some(unit) = self.aac.pull(false)? {
                return Ok(Some(unit));
            }
            let Some(pcm) = self.source.next()? else {
                return self.aac.pull(true);
            };
            self.aac.pcm.extend(pcm);
        }
        Ok(None)
    }
}

/// Stateful AC-3 / E-AC-3 to AAC-LC conversion for broadcast streams.
/// Accepts complete syncframes and emits 1024-sample stereo ADTS units.
/// A discontinuity requires a fresh instance.
pub struct DolbyAac {
    decoder: AudioDecoder,
    aac: Aac,
}

impl DolbyAac {
    pub fn new(sample_rate: u32) -> Result<Self> {
        ensure!(
            matches!(sample_rate, 32000 | 44100 | 48000),
            "unsupported broadcast rate"
        );
        let decoder = AudioDecoder::dolby(sample_rate)?;
        Ok(Self {
            decoder,
            aac: Aac::new(sample_rate)?,
        })
    }

    pub fn audio_specific_config(&self) -> &[u8] {
        &self.aac.asc
    }

    pub fn push(&mut self, frame: &[u8]) -> Result<Vec<Vec<u8>>> {
        ensure!(!self.aac.done && frame.len() <= 4096, "invalid Dolby frame");
        self.decoder
            .send(frame.to_vec(), self.decoder.samples as i64)?;
        self.drain(false)
    }

    pub fn finish(&mut self) -> Result<Vec<Vec<u8>>> {
        if self.aac.done {
            return Ok(Vec::new());
        }
        self.decoder.finish()?;
        self.drain(true)
    }

    fn drain(&mut self, finish: bool) -> Result<Vec<Vec<u8>>> {
        while let Some((_, pcm)) = self.decoder.receive()? {
            self.aac.pcm.extend(pcm);
        }
        let mut out = Vec::new();
        while let Some(unit) = self.aac.pull(finish)? {
            out.push(self.aac.adts(&unit)?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn pack_i16_le(samples: &[i16]) -> Vec<u8> {
        samples.iter().flat_map(|s| s.to_le_bytes()).collect()
    }

    #[test]
    fn downmix_6_1_and_7_1_surround_to_stereo_preserves_channels_and_omits_lfe() {
        // 6.1 WAVE order: FL, FR, FC, LFE, BC, SL, SR
        let frame_6_1: [i16; 7] = [4000, -2000, 2000, 30000, 1000, 2000, -1000];
        let stereo_6_1 = downmix_interleaved_i16_to_stereo(&pack_i16_le(&frame_6_1), 1).unwrap();
        let (exp_l6, exp_r6) = mix(4000., -2000., 2000., 2000. + 500., -1000. + 500.);
        assert_eq!(
            stereo_6_1,
            vec![exp_l6.round() as i16, exp_r6.round() as i16]
        );

        // 7.1 WAVE order: FL, FR, FC, LFE, BL, BR, SL, SR
        let frame_7_1: [i16; 8] = [3000, 1000, 2000, 32000, 1500, -500, 1000, 2500];
        let stereo_7_1 = downmix_interleaved_i16_to_stereo(&pack_i16_le(&frame_7_1), 1).unwrap();
        let (exp_l7, exp_r7) = mix(3000., 1000., 2000., 1500. + 1000., -500. + 2500.);
        assert_eq!(
            stereo_7_1,
            vec![exp_l7.round() as i16, exp_r7.round() as i16]
        );
    }

    #[test]
    fn dts_hd_core_slicing_extracts_coherent_acoustics_core_and_rejects_short_packets() {
        // Construct a minimal valid big-endian Coherent Acoustics DTS core header (48 kHz, stereo, 96-byte core).
        // Sync: 0x7FFE8001 (32b), ftype=1 (1b), short=31 (5b), cpf=0 (1b), nblks=7 (7b -> 256 samples),
        // fsize=95 (14b -> 96 bytes), amode=2 (6b -> stereo), sfreq=13 (4b -> 48000 Hz), rate=24 (5b),
        // fixedbit=0 (1b)...
        let mut core = vec![0u8; 96];
        core[0..4].copy_from_slice(&[0x7f, 0xfe, 0x80, 0x01]);
        // Pack bits after 32-bit sync:
        // ftype(1)=1, deficit(5)=31, cpf(1)=0, nblks(7)=7, fsize(14)=95, amode(6)=2, sfreq(4)=13, rate(5)=24
        let mut bits: u64 = 0;
        let mut push = |val: u64, n: u32, cur: &mut u32| {
            *cur -= n;
            bits |= (val & ((1u64 << n) - 1)) << *cur;
        };
        let mut rem = 64u32;
        push(1, 1, &mut rem); // ftype
        push(31, 5, &mut rem); // deficit_sample_count
        push(0, 1, &mut rem); // crc_present
        push(7, 7, &mut rem); // npcmblocks - 1 (>= 5)
        push(95, 14, &mut rem); // frame_size_bytes - 1 (96 bytes)
        push(2, 6, &mut rem); // amode = stereo
        push(13, 4, &mut rem); // sfreq = 48000 Hz
        push(24, 5, &mut rem); // rate
        core[4..12].copy_from_slice(&bits.to_be_bytes());

        let hdr = oxideav_dts::parse_frame_header(&core).expect("valid DTS core header");
        assert_eq!(hdr.frame_size_bytes, 96);
        assert_eq!(hdr.sample_rate_hz(), Some(48_000));

        // Append a simulated DTS-HD MA substream (`0x64582025` + payload) so frame.len() > core_size.
        let mut dtshd = core.clone();
        dtshd.extend_from_slice(&[0x64, 0x58, 0x20, 0x25, 0xaa, 0xbb, 0xcc, 0xdd]);

        use std::sync::{
            atomic::{AtomicUsize, Ordering},
            Arc,
        };
        struct RecordingDecoder {
            seen: Arc<AtomicUsize>,
            id: CodecId,
        }
        impl Decoder for RecordingDecoder {
            fn codec_id(&self) -> &CodecId {
                &self.id
            }
            fn send_packet(&mut self, pkt: &Packet) -> oxideav_core::Result<()> {
                self.seen.store(pkt.data.len(), Ordering::SeqCst);
                Ok(())
            }
            fn receive_frame(&mut self) -> oxideav_core::Result<Frame> {
                Err(oxideav_core::Error::NeedMore)
            }
            fn flush(&mut self) -> oxideav_core::Result<()> {
                Ok(())
            }
        }
        let seen = Arc::new(AtomicUsize::new(0));
        let mut dec = AudioDecoder {
            inner: Backend::Audio(Box::new(RecordingDecoder {
                seen: Arc::clone(&seen),
                id: CodecId::new("dts"),
            })),
            layout: Layout::Dts,
            rate: 48_000,
            dts_mode: None,
            frames: 0,
            samples: 0,
        };
        dec.send(dtshd, 0)
            .expect("DTS-HD packet should slice cleanly to DTS core");
        assert_eq!(seen.load(Ordering::SeqCst), 96);
        assert_eq!(dec.dts_mode, Some(2));

        // Truncated packet (< core_size) must still be rejected.
        assert!(dec.send(core[..80].to_vec(), 0).is_err());
        // Missing DTS sync word must be rejected.
        let mut bad_sync = core;
        bad_sync[0] = 0x00;
        assert!(dec.send(bad_sync, 0).is_err());
    }
}
