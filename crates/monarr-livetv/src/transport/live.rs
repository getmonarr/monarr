//! Incremental fragmented MP4, fed only by the already-authorized TS stream.
//! Keep one video sample until the next decode timestamp gives its duration.
use super::*;
use monarr_probe::fragmented::{self as boxes, Sample, Track};

#[derive(Default)]
struct Runs {
    video: Vec<Sample>,
    audio: Vec<Sample>,
    pictures: Vec<u8>,
    sound: Vec<u8>,
}

impl Runs {
    fn converted(&mut self, next: &mut i64, frames: Vec<Vec<u8>>) -> Result<()> {
        for packet in frames {
            let (_, raw, len) = Sound::frame(AudioKind::Aac, &packet)?;
            if len != packet.len() {
                return Err("unexpected AAC access unit".into());
            }
            self.append(
                false,
                &mp4::PacketIn {
                    data: raw,
                    dts: *next,
                    pts: *next,
                    duration: Some(1024),
                    sync: true,
                },
            )?;
            *next += 1024;
        }
        Ok(())
    }

    fn append(&mut self, video: bool, packet: &mp4::PacketIn<'_>) -> Result<()> {
        if self.video.len() + self.audio.len() >= 4096
            || self.pictures.len() + self.sound.len() + packet.data.len() > 16 * 1024 * 1024
        {
            return Err("live fragment limit".into());
        }
        let (samples, bytes) = if video {
            (&mut self.video, &mut self.pictures)
        } else {
            (&mut self.audio, &mut self.sound)
        };
        let dts = u64::try_from(packet.dts)?;
        if let Some(prev) = samples.last_mut() {
            prev.duration = u32::try_from(dts.checked_sub(prev.dts).ok_or("clock reversed")?)?;
        }
        samples.push(Sample {
            offset: 0,
            dts,
            size: packet.data.len().try_into()?,
            duration: packet.duration.unwrap_or_default().try_into()?,
            cts: (packet.pts - packet.dts).try_into()?,
            sync: packet.sync,
        });
        bytes.extend_from_slice(packet.data);
        Ok(())
    }
}

pub(crate) struct Live {
    decoder: demux::Decoder,
    runs: Runs,
    sequence: u32,
    tail: Vec<u8>,
    dolby: Option<monarr_probe::audio::DolbyAac>,
    converted_samples: i64,
}

impl Live {
    pub(crate) fn new(from_start: bool) -> Self {
        Self {
            decoder: if from_start {
                demux::Decoder::default()
            } else {
                demux::Decoder::live()
            },
            runs: Runs::default(),
            sequence: 0,
            tail: Vec::new(),
            dolby: None,
            converted_samples: 0,
        }
    }
    /// Hub and virtual channels are packet-aligned. For an on-demand HTTP
    /// response, retain only the last incomplete packet across chunks.
    pub(crate) fn push(&mut self, chunk: Option<&[u8]>) -> Result<Option<Vec<u8>>> {
        let runs = &mut self.runs;
        let converter = &mut self.dolby;
        let next = &mut self.converted_samples;
        let mut sink = |sound: Option<Sound>, packet: &mp4::PacketIn<'_>| {
            if let Some(Sound::Dolby { rate, .. }) = sound {
                if converter.is_none() {
                    *converter = Some(monarr_probe::audio::DolbyAac::new(rate)?);
                }
                let frames = converter
                    .as_mut()
                    .ok_or("missing converter")?
                    .push(packet.data)?;
                return runs.converted(next, frames);
            }
            runs.append(sound.is_none(), packet)
        };
        if let Some(mut bytes) = chunk {
            if !self.tail.is_empty() {
                let n = (188 - self.tail.len()).min(bytes.len());
                self.tail.extend_from_slice(&bytes[..n]);
                bytes = &bytes[n..];
                if self.tail.len() < 188 {
                    return Ok(None);
                }
                self.decoder
                    .push(self.tail.as_slice().try_into()?, &mut sink)?;
                self.tail.clear();
            }
            let (packets, tail) = bytes.as_chunks::<188>();
            for packet in packets {
                self.decoder.push(packet, &mut sink)?;
            }
            self.tail.extend_from_slice(tail);
            if runs.video.len() < 2
                || runs.audio.is_empty()
                || runs.video.last().unwrap().dts - runs.video[0].dts < 22500
            {
                return Ok(None);
            }
        } else {
            if !self.tail.is_empty() {
                return Err("partial transport at end of stream".into());
            }
            self.decoder.finish(&mut sink)?;
            if let Some(dolby) = converter {
                runs.converted(next, dolby.finish()?)?;
            }
        }

        let p = &self.decoder.program;
        let a = p.audio.ok_or("missing live audio")?;
        let (config, width, height) = p.video.as_ref().ok_or("missing live picture")?;
        if p.video_start.abs_diff(p.audio_start) > 180000 {
            return Err("misaligned tracks".into());
        }
        let base = p.video_start.min(p.audio_start);
        let mut out = Vec::new();
        if self.sequence == 0 {
            let picture = boxes::visual_entry(*width, *height, mp4::VisualCodec::Avc, config)?;
            let audio = match a {
                Sound::Aac(raw) => {
                    boxes::aac_entry(raw.rate(), u16::from(raw.channels), &raw.asc())?
                }
                Sound::Dolby { rate, .. } => boxes::aac_entry(
                    rate,
                    2,
                    converter
                        .as_ref()
                        .ok_or("missing converter")?
                        .audio_specific_config(),
                )?,
            };
            out = boxes::init(
                &Track {
                    entry: &picture,
                    scale: CLOCK,
                    width: u32::from(*width) << 16,
                    height: u32::from(*height) << 16,
                },
                &Track {
                    entry: &audio,
                    scale: a.rate(),
                    width: 0,
                    height: 0,
                },
            );
        }
        let mut current = std::mem::take(runs);
        if chunk.is_some() {
            let pending = current.video.pop().ok_or("missing pending video")?;
            runs.pictures = current
                .pictures
                .split_off(current.pictures.len() - pending.size as usize);
            runs.video.push(pending);
        } else if let Some(last) = current.video.last_mut() {
            last.duration = p.video_delta;
        }
        for s in &mut current.video {
            s.dts += (p.video_start - base) as u64;
        }
        let delay = ((p.audio_start - base) as u64 * u64::from(a.rate()) + 45000) / 90000;
        for s in &mut current.audio {
            s.dts += delay;
        }
        current.pictures.extend_from_slice(&current.sound);
        self.sequence = self.sequence.checked_add(1).ok_or("fragment count limit")?;
        out.extend(boxes::fragment(
            self.sequence,
            &current.video,
            &current.audio,
            current.pictures,
        ));
        Ok(Some(out))
    }
}

/// Software browser conversion of a verified virtual-channel file. Video and
/// audio read independent logical positions from the same authorized handle.
/// Each pull encodes about 100 ms of pictures and the corresponding AAC.
#[cfg(unix)]
pub(crate) struct LocalWeb {
    video: monarr_probe::transcode::AvcStream,
    audio: monarr_probe::audio::AudioEncoder,
    position: u64,
    audio_position: u64,
    stop: u64,
    sequence: u32,
}

#[cfg(unix)]
impl LocalWeb {
    pub(super) fn open(file: File, offset: u64, remaining: u64) -> Result<Self> {
        let start = offset as f64;
        let video = monarr_probe::transcode::AvcStream::open(file.try_clone()?, start, 0, None)?;
        let audio = monarr_probe::audio::AudioEncoder::open(file, 0, start)?;
        let (last, duration, _) = video.schedule().last().ok_or("no scheduled picture")?;
        let video_end = last
            .checked_add(u64::from(duration))
            .ok_or("video duration overflow")?;
        let stop = if remaining == 0 {
            video_end
        } else {
            remaining
                .checked_mul(u64::from(CLOCK))
                .ok_or("slot duration overflow")?
                .min(video_end)
        };
        Ok(Self {
            video,
            audio,
            position: 0,
            audio_position: 0,
            stop,
            sequence: 0,
        })
    }

    fn header(&self) -> Result<Vec<u8>> {
        let (width, height) = (self.video.width(), self.video.height());
        let picture = self.video.visual_entry()?;
        let sound = boxes::aac_entry(
            self.audio.sample_rate(),
            self.audio.channels(),
            self.audio.audio_specific_config(),
        )?;
        Ok(boxes::init(
            &Track {
                entry: &picture,
                scale: CLOCK,
                width: u32::from(width) << 16,
                height: u32::from(height) << 16,
            },
            &Track {
                entry: &sound,
                scale: self.audio.sample_rate(),
                width: 0,
                height: 0,
            },
        ))
    }

    pub(super) fn next_chunk(&mut self) -> Result<Option<(std::time::Duration, Vec<u8>)>> {
        let first = self.position;
        let mut runs = Runs::default();
        while self.position < self.stop && self.position - first < u64::from(CLOCK) / 10 {
            let Some(frame) = self.video.next_packet()? else {
                break;
            };
            if frame.dts != self.position || frame.duration == 0 || (frame.dts == 0 && !frame.sync)
            {
                return Err("invalid encoded picture timing".into());
            }
            let duration = u64::from(frame.duration).min(self.stop - self.position);
            runs.append(
                true,
                &mp4::PacketIn {
                    data: &frame.data,
                    dts: frame.dts.try_into()?,
                    pts: frame.dts.try_into()?,
                    duration: Some(duration),
                    sync: frame.sync,
                },
            )?;
            self.position += duration;
        }
        if runs.video.is_empty() {
            return Ok(None);
        }
        let rate = self.audio.sample_rate();
        // Compare original sample positions. Rounding one AAC duration to
        // transport ticks repeatedly would desynchronize 44.1 kHz tracks.
        let audio_until =
            |at: u64| (at * u64::from(rate) + u64::from(CLOCK / 2)) / u64::from(CLOCK);
        let last_sample = audio_until(self.stop);
        while self.audio_position < audio_until(self.position) {
            let Some(frame) = self.audio.next_packet()? else {
                break;
            };
            // The final AAC access unit can contain padding. Its presented
            // duration ends at the slot or video boundary in the sample clock.
            let duration = (last_sample - self.audio_position).min(1024);
            runs.append(
                false,
                &mp4::PacketIn {
                    data: &frame,
                    dts: self.audio_position.try_into()?,
                    pts: self.audio_position.try_into()?,
                    duration: Some(duration),
                    sync: true,
                },
            )?;
            self.audio_position += duration;
        }
        if self.audio_position == 0 {
            return Err("no encoded audio".into());
        }
        let mut out = if self.sequence == 0 {
            self.header()?
        } else {
            Vec::new()
        };
        self.sequence = self.sequence.checked_add(1).ok_or("fragment count limit")?;
        runs.pictures.extend_from_slice(&runs.sound);
        out.extend(boxes::fragment(
            self.sequence,
            &runs.video,
            &runs.audio,
            runs.pictures,
        ));
        let delay = std::time::Duration::from_micros(micros(0, first.try_into()?, CLOCK) as u64);
        Ok(Some((delay, out)))
    }
}
