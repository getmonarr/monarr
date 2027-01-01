//! Native display-order transcoding. The presentation clock comes from the
//! original samples, including B-frame reordering, edit offsets and VFR.
use std::{collections::VecDeque, fs::File, iter::Skip};

use crate::{
    encode::{Codec, Settings, VideoEncoder},
    input::{Input, Packets},
    video::{Picture, Video},
};
use anyhow::{bail, ensure, Context, Result};
use containr::{Track, TrackKind};

use crate::clock::{rescale, MICROSECONDS as CLOCK};
const PLAYBACK_CLOCK: u32 = 90_000;

#[derive(Clone, Copy)]
struct Stamp {
    pts: u64,
    duration: u32,
}

struct Pictures {
    decoder: Video,
    mapping: Option<tone::Transfer>,
    packets: Skip<Packets>,
    schedule: Vec<Stamp>,
    pending: VecDeque<Picture>,
    skip: usize,
    drained: bool,
    width: u16,
    height: u16,
    fps: (u32, u32),
}

fn geometry(t: &Track) -> Result<(u16, u16)> {
    let (w, h) = if let Some(v) = t.video() {
        (v.width, v.height)
    } else {
        let v = t
            .matroska
            .as_ref()
            .and_then(|m| m.video.as_ref())
            .context("missing Matroska picture geometry")?;
        ensure!(
            v.crop == [0; 4] && v.projection.is_none() && v.interlaced != 1,
            "unsupported video crop, projection or interlacing"
        );
        (
            u16::try_from(v.pixel_width)?,
            u16::try_from(v.pixel_height)?,
        )
    };
    ensure!(
        (16..=4096).contains(&w)
            && (16..=4096).contains(&h)
            && u32::from(w) * u32::from(h) <= 4096 * 2304
            && w % 2 == 0
            && h % 2 == 0,
        "unsupported native picture size"
    );
    Ok((w, h))
}

impl Pictures {
    fn open(input: &Input, t: &Track, start: Option<f64>, mode: tone::Mode) -> Result<Self> {
        let mapping = tone::select(t, mode)?;
        let (width, height) = geometry(t)?;
        let decoder = Video::open(t)?;
        let clock = if start.is_some() {
            PLAYBACK_CLOCK
        } else {
            CLOCK
        };
        let origin = match t.edit_list.entries.as_slice() {
            [] => 0,
            [edit] if edit.media_time >= 0 && edit.media_rate == 65536 => edit.media_time,
            _ => bail!("unsupported video edits"),
        };
        ensure!(
            t.sample_count > 0 && t.sample_count <= 2_000_000,
            "invalid video sample count"
        );
        let mut times = Vec::with_capacity(t.sample_count as usize);
        for packet in input.packets(t.id)? {
            let p = packet?;
            let raw = p.pts.checked_sub(origin).context("invalid start time")?;
            let at = rescale(raw, t.timebase, clock)?;
            ensure!(
                (0..=i64::from(clock) * 604800).contains(&at)
                    && p.size > 0
                    && p.size <= 16 * 1024 * 1024
                    && p.description_index == 1,
                "unsupported video packet"
            );
            let raw_end = raw
                .checked_add(i64::try_from(p.duration.unwrap_or_default())?)
                .context("invalid end time")?;
            let duration = rescale(raw_end, t.timebase, clock)? - at;
            times.push((at as u64, duration as u64, p.index, p.sync));
        }
        ensure!(
            times.len() == t.sample_count as usize,
            "missing video samples"
        );
        times.sort_unstable_by_key(|s| s.0);
        let mut last_duration = times.last().context("missing picture")?.1;
        if last_duration == 0 && times.len() >= 2 {
            last_duration = times[times.len() - 1].0 - times[times.len() - 2].0;
        }
        let end = times[times.len() - 1].0 + last_duration;
        let span = end - times[0].0;
        ensure!(span > 0, "zero video duration");
        let fps_scaled = (times.len() as u64 * u64::from(clock) * 1000 + span / 2) / span;
        ensure!(
            (100..=240_000).contains(&fps_scaled),
            "unsupported frame rate"
        );
        let fps = match fps_scaled {
            23975..=23977 => (24000, 1001),
            29969..=29971 => (30000, 1001),
            59939..=59941 => (60000, 1001),
            v => (v as u32, 1000),
        };
        let start_ticks = match start {
            Some(s) => {
                ensure!(
                    s.is_finite() && (0.0..=604800.).contains(&s),
                    "invalid seek"
                );
                (s * f64::from(clock)).round() as u64
            }
            None => 0,
        };
        ensure!(start_ticks < end, "seek past last picture");
        let first = times
            .partition_point(|s| s.0 <= start_ticks)
            .saturating_sub(1);
        let sync = times[..=first]
            .iter()
            .rposition(|s| s.3)
            .context("no preceding keyframe")?;
        let skip = first - sync;
        ensure!(skip <= 7200, "excessive seek preroll");
        let packets = input.packets(t.id)?.skip(times[sync].2 as usize);
        let mut schedule = Vec::with_capacity(times.len() - first);
        for i in first..times.len() {
            let next = times.get(i + 1).map_or(end, |v| v.0);
            let mut pts = times[i].0.max(start_ticks);
            if i == first && start.is_some() {
                ensure!(
                    pts - start_ticks <= u64::from(clock) / 4,
                    "late initial video"
                );
                pts = start_ticks;
            }
            ensure!(
                next > pts && next - pts <= u64::from(clock) * 10,
                "duplicate or discontinuous video timestamps"
            );
            schedule.push(Stamp {
                pts: pts - start_ticks,
                duration: (next - pts) as u32,
            });
        }
        Ok(Self {
            decoder,
            mapping,
            packets,
            schedule,
            pending: VecDeque::new(),
            skip,
            drained: false,
            width,
            height,
            fps,
        })
    }

    fn next(&mut self, input: &mut Input, cancel: &impl Fn() -> bool) -> Result<Option<Picture>> {
        loop {
            // Seeking may decode a long run of reference pictures before a
            // single output packet. Stop between them if the viewer left.
            ensure!(!cancel(), "transcode cancelled");
            if let Some(pic) = self.pending.pop_front() {
                if self.skip != 0 {
                    self.skip -= 1;
                    continue;
                }
                pic.validate()?;
                ensure!(
                    pic.width == u32::from(self.width) && pic.height == u32::from(self.height),
                    "video size changed"
                );
                return Ok(Some(match self.mapping {
                    Some(map) => map.apply(pic, cancel)?,
                    None => pic,
                }));
            }
            if self.drained {
                return Ok(None);
            }
            let bytes = match self.packets.next().transpose()? {
                Some(p) => Some(input.read(&p)?),
                None => {
                    self.drained = true;
                    None
                }
            };
            self.decoder.push(bytes.as_deref(), &mut |pic| {
                ensure!(self.pending.len() < 32, "excessive decoded frame queue");
                self.pending.push_back(pic);
                Ok(())
            })?;
        }
    }
}

/// A length-prefixed H.264 sample in the 90 kHz playback clock.
pub struct AvcSample {
    pub data: Vec<u8>,
    pub dts: u64,
    pub duration: u32,
    pub sync: bool,
}

/// Bounded, pull-based video conversion used by the browser player.
/// There is no temporary movie and decoding stops when the client disconnects.
pub struct AvcStream {
    input: Input,
    source: Pictures,
    encoder: VideoEncoder,
    emitted: usize,
}

impl AvcStream {
    pub fn open(
        file: File,
        start_secs: f64,
        max_height: u32,
        bitrate_bps: Option<u32>,
    ) -> Result<Self> {
        let input = Input::open(file)?;
        let track = input
            .tracks()
            .iter()
            .find(|t| t.kind == TrackKind::Video)
            .context("missing video")?;
        ensure!(
            !track
                .video()
                .and_then(|v| v.pixel_aspect)
                .is_some_and(|p| p.h_spacing != p.v_spacing)
                && track.matrix == [65536, 0, 0, 0, 65536, 0, 0, 0, 1073741824],
            "unsupported rotation or pixel aspect"
        );
        let source = Pictures::open(&input, track, Some(start_secs), tone::Mode::Playback)?;
        let (mut width, mut height) = (source.width, source.height);
        if max_height > 0 && max_height < u32::from(height) {
            let h = max_height & !1;
            let w = (u32::from(width) * h + u32::from(height)) / (2 * u32::from(height)) * 2;
            width = u16::try_from(w)?;
            height = u16::try_from(h)?;
        }
        let encoder = VideoEncoder::new(
            width,
            height,
            Settings {
                codec: Codec::Avc,
                fps: source.fps,
                quality: Some(23),
                preset: Some("veryfast"),
                bitrate: bitrate_bps,
            },
        )?;
        ensure!(!encoder.config.is_empty(), "no AVC configuration");
        Ok(Self {
            input,
            source,
            encoder,
            emitted: 0,
        })
    }

    pub fn width(&self) -> u16 {
        self.encoder.width
    }
    pub fn height(&self) -> u16 {
        self.encoder.height
    }
    pub fn avcc(&self) -> &[u8] {
        &self.encoder.config
    }

    /// Encoded playback uses a fresh sample entry. Never copy HDR tags
    /// onto an SDR picture.
    pub fn visual_entry(&self) -> std::io::Result<Vec<u8>> {
        let mut entry = crate::fragmented::visual_entry(
            self.width(),
            self.height(),
            containr::mp4::VisualCodec::Avc,
            self.avcc(),
        )?;
        if self.source.mapping.is_some() {
            entry.extend_from_slice(b"\0\0\0\x13colrnclx\0\x01\0\x01\0\x01\0");
            let size = (entry.len() as u32).to_be_bytes();
            entry[..4].copy_from_slice(&size);
        }
        Ok(entry)
    }

    pub fn schedule(&self) -> impl Iterator<Item = (u64, u32, bool)> + '_ {
        self.source.schedule.iter().enumerate().map(|(i, s)| {
            (
                s.pts,
                s.duration,
                i.is_multiple_of(self.encoder.gop as usize),
            )
        })
    }

    pub fn next_packet(&mut self) -> Result<Option<AvcSample>> {
        self.next_packet_with_cancel(|| false)
    }

    pub fn next_packet_with_cancel(
        &mut self,
        cancel: impl Fn() -> bool,
    ) -> Result<Option<AvcSample>> {
        let Some(picture) = self.source.next(&mut self.input, &cancel)? else {
            ensure!(
                self.emitted == self.source.schedule.len(),
                "incomplete playback decode"
            );
            return Ok(None);
        };
        let stamp = self
            .source
            .schedule
            .get(self.emitted)
            .context("extra decoded picture")?;
        let converted = resize(picture, self.encoder.width, self.encoder.height)?;
        ensure!(!cancel(), "transcode cancelled");
        let mut units = self.encoder.push(Some(converted))?;
        ensure!(units.len() == 1, "unexpected AVC delay");
        let unit = units.pop().context("missing AVC frame")?;
        ensure!(
            unit.sync == self.emitted.is_multiple_of(self.encoder.gop as usize),
            "unexpected keyframe timing"
        );
        self.emitted += 1;
        Ok(Some(AvcSample {
            data: unit.data,
            dts: stamp.pts,
            duration: stamp.duration,
            sync: unit.sync,
        }))
    }
}

fn resize(mut pic: Picture, width: u16, height: u16) -> Result<Picture> {
    if pic.depth > 8 {
        for p in &mut pic.planes {
            let shift = pic.depth - 8;
            *p = p
                .as_chunks::<2>()
                .0
                .iter()
                .map(|&s| {
                    let v = u32::from(u16::from_le_bytes(s));
                    ((v + (1 << (shift - 1))) >> shift).min(255) as u8
                })
                .collect();
        }
        pic.depth = 8;
    }
    if (pic.width, pic.height) == (u32::from(width), u32::from(height)) {
        return Ok(pic);
    }
    let axis = |n: usize, d: usize| {
        (0..d)
            .map(|i| {
                let p = ((2 * i + 1) * n * 128 / d)
                    .saturating_sub(128)
                    .min((n - 1) * 256);
                (p / 256, (p / 256 + 1).min(n - 1), (p % 256) as u32)
            })
            .collect::<Vec<_>>()
    };
    for (plane, div) in pic.planes.iter_mut().zip([1, 2, 2]) {
        let (sw, sh) = (pic.width as usize / div, pic.height as usize / div);
        let (w, h) = (usize::from(width) / div, usize::from(height) / div);
        let mut scaled = Vec::with_capacity(w * h);
        let xs = axis(sw, w);
        for (y0, y1, fy) in axis(sh, h) {
            for &(x0, x1, fx) in &xs {
                let row = |y| {
                    u32::from(plane[y * sw + x0]) * (256 - fx) + u32::from(plane[y * sw + x1]) * fx
                };
                scaled.push(((row(y0) * (256 - fy) + row(y1) * fy + 32768) >> 16) as u8);
            }
        }
        *plane = scaled;
    }
    pic.width = u32::from(width);
    pic.height = u32::from(height);
    Ok(pic)
}
mod mux;
pub(crate) mod tone;

/// One CPU recipe. An empty stream list retains every stream.
pub struct Options {
    codec: Option<Codec>,
    mkv: bool,
    pub quality: Option<u8>,
    pub preset: Option<String>,
    pub streams: Vec<usize>,
    /// Explicitly convert tagged HDR to SDR. Never implicit on offline conversions.
    pub tone_map: bool,
}

impl Options {
    pub fn new(codec: &str, container: &str) -> Result<Self> {
        let codec = if codec == "copy" {
            None
        } else {
            Some(Codec::parse(codec)?)
        };
        let mkv = match container {
            "mp4" => false,
            "mkv" => true,
            _ => bail!("expected an MP4 or MKV target"),
        };
        Ok(Self {
            codec,
            mkv,
            quality: None,
            preset: None,
            streams: Vec::new(),
            tone_map: false,
        })
    }
    fn includes(&self, index: usize) -> bool {
        self.streams.is_empty() || self.streams.contains(&index)
    }
}

/// Convert the primary video and retain selected sound, subtitles, chapters
/// and metadata. The caller owns staging and independent validation. On
/// failure the supplied output must be discarded.
pub fn convert(
    input: File,
    output: &mut File,
    opts: &Options,
    cancel: impl Fn() -> bool,
) -> Result<u64> {
    ensure!(!cancel(), "transcode cancelled");
    let before = input.metadata()?;
    let witness = input.try_clone()?;
    ensure!(
        output.metadata()?.len() == 0,
        "expected an empty staging file"
    );
    let mut source = Input::open(input)?;
    ensure!(
        opts.streams.iter().all(|i| *i < source.tracks().len())
            && opts.streams.windows(2).all(|p| p[0] < p[1]),
        "unsupported stream selection"
    );
    ensure!(
        !opts.tone_map || opts.codec == Some(Codec::Avc),
        "tone mapping requires H.264 output"
    );
    let count = if let Some(codec) = opts.codec {
        let track = source
            .tracks()
            .iter()
            .enumerate()
            .find(|(i, t)| opts.includes(*i) && t.kind == TrackKind::Video)
            .map(|(_, t)| t)
            .context("missing selected video")?;
        let id = track.id;
        let mode = if opts.tone_map {
            tone::Mode::ToSdr
        } else {
            tone::Mode::Preserve
        };
        let mut reader = Pictures::open(&source, track, None, mode)?;
        let mut enc = VideoEncoder::new(
            reader.width,
            reader.height,
            Settings {
                codec,
                fps: reader.fps,
                quality: opts.quality,
                preset: opts.preset.as_deref(),
                bitrate: None,
            },
        )?;
        let mut sink = None;
        let mut dest = Some(output);
        let mut written = 0;
        loop {
            ensure!(!cancel(), "transcode cancelled");
            let pic = reader
                .next(&mut source, &cancel)?
                .map(|pic| resize(pic, enc.width, enc.height))
                .transpose()?;
            let finish = pic.is_none();
            for unit in enc.push(pic)? {
                ensure!(!cancel(), "transcode cancelled");
                if let Some(file) = dest.take() {
                    sink = Some(mux::Sink::open(
                        &mut source,
                        file,
                        opts,
                        Some((&enc, &reader.schedule, id)),
                    )?);
                }
                let mux = sink.as_mut().context("missing output")?;
                let stamp = *reader
                    .schedule
                    .get(written)
                    .context("too many encoded pictures")?;
                mux.copy_until(&mut source, stamp.pts, &cancel)?;
                mux.video(&unit, stamp)?;
                written += 1;
            }
            if finish {
                break;
            }
        }
        ensure!(
            written == reader.schedule.len(),
            "encoded frame count mismatch"
        );
        let mut mux = sink.context("empty encoded stream")?;
        mux.copy_until(&mut source, u64::MAX, &cancel)?;
        mux.finish()?;
        written as u64
    } else {
        ensure!(
            opts.quality.is_none() && opts.preset.is_none(),
            "unexpected encoder options"
        );
        let mut mux = mux::Sink::open(&mut source, output, opts, None)?;
        let count = mux.copy_until(&mut source, u64::MAX, &cancel)?;
        ensure!(count > 0, "empty packet copy");
        mux.finish()?;
        count
    };
    let after = witness.metadata()?;
    ensure!(
        before.len() == after.len() && before.modified()? == after.modified()?,
        "input changed during conversion"
    );
    ensure!(!cancel(), "transcode cancelled");
    Ok(count)
}
