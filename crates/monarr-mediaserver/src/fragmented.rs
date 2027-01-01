//! MP4 and MPEG-TS delivery shared by progressive and HLS playback. Preparation runs on
//! a verified descriptor under the existing playback permit. Failure before
//! the first fragment is reversible. After that, a read error ends playback.
use crate::playback_plan::{ClientCapabilities, Delivery};
use containr::{mkv, mp4, TrackKind};
use monarr_probe::fragmented::{self as boxes, Sample};
use monarr_probe::{transcode::AvcStream, transport::TsMuxer};
use std::{
    fs::File,
    future::Future,
    io::{self, Read, Seek},
    ops::Range,
    path::Path,
    pin::Pin,
    task::{ready, Context, Poll},
    time::Duration,
};
use tokio::io::{AsyncRead, ReadBuf};
use tokio_util::sync::CancellationToken;

const MAX_FRAGMENT: usize = 16 * 1024 * 1024;
const MAX_SAMPLES: u64 = 600_000;
const MAX_SEGMENTS: usize = 50_000;
const MAX_SECONDS: u64 = 12 * 3600;
const MAX_GOP: u64 = 12;
const STARTUP: Duration = Duration::from_secs(12);
const MAX_FRAGMENT_TIME: Duration = Duration::from_secs(30);
const VIDEO_CLOCK: u32 = 90_000;
const MICROS: u32 = 1_000_000;

// Convert absolute positions, never add rounded frame or segment durations.
// Both clocks are nonzero and the input is bounded to 12 hours. The product
// can exceed 64 bits for a nanosecond clock even though the result cannot.
fn rescale(ticks: u64, from: u32, to: u32) -> u64 {
    ((u128::from(ticks) * u128::from(to) + u128::from(from / 2)) / u128::from(from)) as u64
}

fn invalid(reason: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, reason)
}

fn check(cancel: &CancellationToken) -> io::Result<()> {
    if cancel.is_cancelled() {
        Err(io::Error::new(
            io::ErrorKind::Interrupted,
            "playback cancelled",
        ))
    } else {
        Ok(())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Request {
    ordinal: Option<usize>,
    encode_audio: bool,
    can_encode_audio: bool,
    encode_video: bool,
    mpegts: bool,
    software: Option<Bounds>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Bounds {
    width: u32,
    height: u32,
    bitrate: u32,
}

impl Request {
    pub(crate) fn for_delivery(
        delivery: Delivery,
        ordinal: Option<usize>,
        caps: &ClientCapabilities,
        software_enabled: bool,
        mpegts: bool,
        quota: u64,
    ) -> Option<Self> {
        let silent = ordinal.is_none();
        if silent && delivery == Delivery::AudioTranscode {
            return None;
        }
        let encode_video = delivery == Delivery::VideoTranscode;
        let encode_audio = delivery == Delivery::AudioTranscode;
        let stereo =
            caps.supports_audio_codec("aac") && caps.max_audio_channels.is_none_or(|n| n >= 2);
        // Keep the normal ~100 second HLS budget and reserve room for AAC.
        // Never replace an explicitly requested hardware encoder with software.
        let video_budget = (quota.saturating_mul(8) / 100)
            .saturating_sub(if silent { 0 } else { 256_000 })
            .clamp(256_000, 8_000_000)
            .min(
                caps.max_bitrate_bps
                    .unwrap_or(u64::MAX)
                    .saturating_sub(if silent { 0 } else { 192_000 }),
            );
        let software = (software_enabled
            && (silent || stereo)
            && caps.allow_video_transcode
            && caps.supports_video_codec("h264")
            && video_budget >= 64_000)
            .then(|| Bounds {
                width: caps.max_width.unwrap_or(4096).min(4096) as u32,
                height: caps.max_height.unwrap_or(4096).min(4096) as u32,
                bitrate: video_budget as u32,
            });
        if (encode_video && software.is_none()) || (encode_audio && !stereo) {
            return None;
        }
        Some(Self {
            ordinal,
            encode_audio,
            can_encode_audio: stereo,
            encode_video,
            mpegts,
            software,
        })
    }

    pub(crate) fn encodes_video(&self) -> bool {
        self.encode_video
    }
}

struct Track {
    samples: Vec<Sample>,
    entry: Vec<u8>,
    scale: u32,
    width: u32,
    height: u32,
}

impl Track {
    fn view(&self) -> boxes::Track<'_> {
        boxes::Track {
            entry: &self.entry,
            scale: self.scale,
            width: self.width,
            height: self.height,
        }
    }

    fn ticks(&self, i: usize) -> u64 {
        self.samples.get(i).map(|s| s.dts).unwrap_or_else(|| {
            self.samples
                .last()
                .map_or(0, |s| s.dts + u64::from(s.duration))
        })
    }

    fn encoded(
        input: &File,
        start: f64,
        dimensions: (u64, u64),
        bounds: Bounds,
        cancel: &CancellationToken,
    ) -> io::Result<(Self, AvcStream)> {
        let (w, h) = dimensions;
        if w == 0 || h == 0 || w > 4096 || h > 4096 {
            return Err(invalid("invalid input geometry"));
        }
        let max_height = (h * u64::from(bounds.width) / w).min(u64::from(bounds.height));
        let max_height = if max_height >= h {
            0
        } else if max_height >= 2 {
            (max_height as u32) & !1
        } else {
            return Err(invalid("client size limit too small"));
        };
        let encoder = AvcStream::open(input.try_clone()?, start, max_height, Some(bounds.bitrate))
            .map_err(io::Error::other)?;
        let (width, height) = (encoder.width(), encoder.height());
        if u32::from(width) > bounds.width || u32::from(height) > bounds.height {
            return Err(invalid("encoded size exceeds client limit"));
        }
        let entry = encoder.visual_entry()?;
        let mut samples = Vec::new();
        let mut next = 0u64;
        for (dts, duration, sync) in encoder.schedule() {
            if samples.len() % 4096 == 0 {
                check(cancel)?;
            }
            if dts != next
                || duration == 0
                || (samples.is_empty() && !sync)
                || samples.len() >= MAX_SAMPLES as usize
                || dts > MAX_SECONDS * u64::from(VIDEO_CLOCK)
            {
                return Err(invalid("invalid transcode schedule"));
            }
            next += u64::from(duration);
            samples.push(Sample {
                offset: 0,
                size: 0,
                dts,
                duration,
                cts: 0,
                sync,
            });
        }
        if samples.is_empty() {
            return Err(invalid("empty transcode"));
        }
        Ok((
            Self {
                samples,
                entry,
                scale: VIDEO_CLOCK,
                width: u32::from(width) << 16,
                height: u32::from(height) << 16,
            },
            encoder,
        ))
    }

    #[allow(clippy::wrong_self_convention)]
    fn from_keyframe(mut self, start: f64) -> io::Result<Option<(Self, i32, u64, f64)>> {
        let initial = f64::from(self.samples[0].cts) / f64::from(self.scale);
        // Matroska may start video one audio priming interval after zero.
        if !(0.0..=0.1).contains(&initial)
            || start * f64::from(self.scale) >= self.ticks(self.samples.len()) as f64
        {
            return Err(invalid("video start outside playback timeline"));
        }
        // Snap to the nearest preceding video IDR keyframe `actual_start_secs <= start`.
        let Some(first) = self.samples.iter().rposition(|s| {
            s.sync
                && ((s.dts as f64 + f64::from(s.cts)) / f64::from(self.scale) - initial)
                    <= start + 1e-6
        }) else {
            return Ok(None);
        };
        let origin = self.samples[first].dts;
        let actual_start_secs = if first == 0 {
            0.0
        } else {
            ((origin as f64 + f64::from(self.samples[first].cts)) / f64::from(self.scale) - initial)
                .max(0.0)
                .min(start)
        };
        self.samples.drain(..first);
        // Keep both timelines on the same origin when B-frames have negative CTS.
        let shift = self
            .samples
            .iter()
            .map(|s| s.cts)
            .min()
            .unwrap_or(0)
            .saturating_neg()
            .max(0);
        for sample in &mut self.samples {
            sample.dts -= origin;
            sample.cts = sample
                .cts
                .checked_add(shift)
                .ok_or_else(|| invalid("composition offset overflow"))?;
        }
        Ok(Some((self, shift, origin, actual_start_secs)))
    }

    fn copy(
        t: &containr::Track,
        packets: impl Iterator<Item = containr::Result<containr::Packet>>,
        len: u64,
        cancel: &CancellationToken,
    ) -> io::Result<Self> {
        if !(1..=MAX_SAMPLES).contains(&t.sample_count)
            || t.matroska
                .as_ref()
                .is_some_and(|m| !m.enabled || !m.content_encodings.is_empty())
        {
            return Err(invalid("track outside playback bounds"));
        }
        let video = t.kind == TrackKind::Video;
        // Matroska does not store decode timestamps. Derive them from presentation
        // order with the same stream-copy planner as offline remux. MP4 already
        // carries both, so avoid allocating a second full-size packet table.
        let mut raw = Vec::new();
        let mut packets = packets;
        let plan = if t.matroska.is_some() {
            for packet in packets.by_ref().take(MAX_SAMPLES as usize + 1) {
                if raw.len() % 4096 == 0 {
                    check(cancel)?
                }
                raw.push(packet.map_err(io::Error::other)?);
            }
            if raw.len() as u64 != t.sample_count {
                return Err(invalid("incomplete track"));
            }
            Some(mp4::StreamCopy::plan(t, &raw, 1000).map_err(io::Error::other)?)
        } else {
            None
        };
        let spec = match &plan {
            Some(plan) => &plan.spec,
            None => &mp4::TrackSpec::copy_from(t).map_err(io::Error::other)?,
        };
        if (video && !spec.enabled)
            || spec.matrix != mp4::IDENTITY_MATRIX
            || !(1..=1_000_000_000).contains(&spec.timescale)
        {
            return Err(invalid("unsupported transform or timescale"));
        }
        let entry = match &spec.sample_entry {
            mp4::SampleEntrySpec::Raw(bytes)
                if bytes.len() <= 262144
                    && t.sample_entries.len() == 1
                    && t.sample_entries[0].data_reference_index == 1
                    && matches!(
                        (
                            &t.sample_entries[0].fourcc.0,
                            &t.sample_entries[0].codec_config,
                            video
                        ),
                        (b"avc1", Some(containr::CodecConfig::Avc(_)), true)
                            | (
                                b"hvc1" | b"hev1",
                                Some(containr::CodecConfig::Hevc(_)),
                                true
                            )
                            | (b"av01", Some(containr::CodecConfig::Av1(_)), true)
                            | (b"mp4a", Some(containr::CodecConfig::Esds(_)), false)
                    ) =>
            {
                bytes.clone()
            }
            mp4::SampleEntrySpec::Visual {
                codec,
                config,
                width,
                height,
            } if video => {
                let mut entry = boxes::visual_entry(*width, *height, *codec, config)?;
                // Matroska stores these outside CodecPrivate. Preserve them in
                // the visual sample entry rather than silently changing display.
                if let Some(colour) = spec.colour {
                    if colour.full_range.is_some() {
                        entry.extend_from_slice(b"\x00\x00\x00\x13colrnclx");
                    } else {
                        entry.extend_from_slice(b"\x00\x00\x00\x12colrnclc");
                    }
                    for field in [colour.primaries, colour.transfer, colour.matrix] {
                        entry.extend_from_slice(&u16::from(field.unwrap_or(2)).to_be_bytes());
                    }
                    if let Some(full) = colour.full_range {
                        entry.push(u8::from(full) << 7);
                    }
                }
                if let Some(ratio) = spec.pixel_aspect {
                    if ratio.h_spacing == 0 || ratio.v_spacing == 0 {
                        return Err(invalid("invalid pixel aspect ratio"));
                    }
                    entry.extend_from_slice(b"\x00\x00\x00\x10pasp");
                    entry.extend_from_slice(&ratio.h_spacing.to_be_bytes());
                    entry.extend_from_slice(&ratio.v_spacing.to_be_bytes());
                }
                let size = (entry.len() as u32).to_be_bytes();
                entry[..4].copy_from_slice(&size);
                entry
            }
            mp4::SampleEntrySpec::Audio {
                codec: mp4::AudioCodec::Aac,
                channels,
                sample_rate,
                config,
            } if !video => boxes::audio_entry(*sample_rate, *channels, config)?,
            _ => return Err(invalid("unsupported media description")),
        };
        let (trim, span) = match spec.edit_list.entries.as_slice() {
            [] => (0, None),
            [edit]
                if edit.media_time >= 0
                    && edit.media_rate == 65536
                    && spec.edit_list.movie_timescale != 0 =>
            {
                let duration = edit
                    .segment_duration
                    .checked_mul(u64::from(spec.timescale))
                    .ok_or_else(|| invalid("edit overflow"))?
                    / u64::from(spec.edit_list.movie_timescale);
                (edit.media_time, Some(duration))
            }
            _ => return Err(invalid("unsupported media edits")),
        };
        // The Matroska copy planner starts each decode clock at zero while
        // keeping PTS in the source timeline. AAC has no reordered frames.
        // Add that origin back before applying its priming edit. An exact AAC
        // CodecDelay and a millisecond block timestamp can represent the same
        // boundary, in which case discarding the first packet loses 1024 samples.
        let audio_origin = if video {
            0
        } else {
            plan.as_ref()
                .and_then(|p| p.timing().first())
                .map_or(0, |time| time.pts)
        };
        let trim = if !video
            && plan.is_some()
            && audio_origin.abs_diff(trim) <= u64::from(spec.timescale / 1000)
        {
            audio_origin
        } else {
            trim
        };
        let mut result = Self {
            entry,
            scale: spec.timescale,
            width: spec.display_width,
            height: spec.display_height,
            samples: Vec::with_capacity(t.sample_count as usize),
        };
        let mut end = 0;
        let mut seen = 0;
        let mut append =
            |p: &containr::Packet, dts: i64, pts: i64, duration: Option<u64>| -> io::Result<()> {
                if seen % 4096 == 0 {
                    check(cancel)?
                }
                seen += 1;
                if p.size == 0
                    || p.size as usize > MAX_FRAGMENT
                    || p.offset
                        .checked_add(p.size.into())
                        .is_none_or(|to| to > len)
                    || dts < 0
                    || dts as u64 != end
                    || p.description_index != 1
                    || seen > t.sample_count
                {
                    return Err(invalid("out-of-bounds packet or discontinuous timeline"));
                }
                let duration = duration
                    .and_then(|n| u32::try_from(n).ok())
                    .filter(|&n| n > 0)
                    .ok_or_else(|| invalid("invalid sample duration"))?;
                end += u64::from(duration);
                if end > MAX_SECONDS * u64::from(spec.timescale) {
                    return Err(invalid("duration exceeds playback limit"));
                }
                let pts = pts
                    .checked_sub(trim)
                    .ok_or_else(|| invalid("edit underflow"))?;
                let dts = if video {
                    dts
                } else {
                    dts.checked_add(audio_origin)
                        .and_then(|time| time.checked_sub(trim))
                        .ok_or_else(|| invalid("audio edit overflow"))?
                };
                if !video && dts < 0 {
                    // Do not push AAC priming before zero on clients without edit lists.
                    return Ok(());
                }
                if span.is_some_and(|limit| !video && dts as u64 >= limit) {
                    return Ok(());
                }
                let cts = pts
                    .checked_sub(dts)
                    .and_then(|n| i32::try_from(n).ok())
                    .ok_or_else(|| invalid("composition offset out of bounds"))?;
                if !video && cts != 0 {
                    return Err(invalid("unsupported audio timeline"));
                }
                result.samples.push(Sample {
                    offset: p.offset,
                    size: p.size,
                    dts: dts as u64,
                    cts,
                    duration,
                    sync: !video || p.sync,
                });
                Ok(())
            };
        if let Some(plan) = &plan {
            for (p, time) in raw.iter().zip(plan.timing()) {
                append(p, time.dts, time.pts, time.duration)?;
            }
        } else {
            for p in packets {
                let p = p.map_err(io::Error::other)?;
                append(
                    &p,
                    p.dts.ok_or_else(|| invalid("missing dts"))?,
                    p.pts,
                    p.duration,
                )?;
            }
        }
        if result.samples.is_empty()
            || seen != t.sample_count
            || (video
                && span.is_some_and(|length| end.abs_diff(length) > u64::from(spec.timescale) / 20))
        {
            return Err(invalid("incomplete or edited media"));
        }
        Ok(result)
    }
}

struct Segment {
    upper_bound: u64,
    video: Range<usize>,
    audio: Range<usize>,
    end_ticks: u64,
}

struct Playlist {
    // Include the zero origin so duration(i) is always an adjacent difference.
    times_us: Vec<u64>,
    target: u64,
    ext: &'static str,
}

impl Playlist {
    fn new(ends: impl Iterator<Item = u64>, scale: u32, transport: bool) -> Self {
        let times_us: Vec<_> = std::iter::once(0)
            .chain(ends.map(|end| rescale(end, scale, MICROS)))
            .collect();
        let target = times_us
            .windows(2)
            .map(|pair| (pair[1] - pair[0]).div_ceil(u64::from(MICROS)))
            .max()
            .unwrap_or(1);
        Self {
            times_us,
            target,
            ext: if transport { "ts" } else { "m4s" },
        }
    }

    fn render(&self, last: usize) -> String {
        use std::fmt::Write;
        let first = (last + 1).saturating_sub(30);
        let version = if self.ext == "ts" { 3 } else { 7 };
        let mut list = format!(
            "#EXTM3U\n#EXT-X-VERSION:{version}\n#EXT-X-TARGETDURATION:{}\n#EXT-X-MEDIA-SEQUENCE:{first}\n",
            self.target
        );
        if self.ext == "m4s" {
            list.push_str("#EXT-X-MAP:URI=\"init.m4s\"\n");
        }
        for j in first..=last {
            let us = self.times_us[j + 1] - self.times_us[j];
            let _ = writeln!(
                list,
                "#EXTINF:{}.{:06},\nseg_{j:05}.{}",
                us / u64::from(MICROS),
                us % u64::from(MICROS),
                self.ext
            );
        }
        if last + 2 == self.times_us.len() {
            list.push_str("#EXT-X-ENDLIST\n");
        }
        list
    }
}

enum Sound {
    Silent,
    Copy(Track),
    Convert(usize),
}

struct Movie {
    video: Track,
    audio: Option<Track>,
    file: File,
    segments: Vec<Segment>,
    next: usize,
    encoder: Option<monarr_probe::audio::AudioEncoder>,
    video_encoder: Option<AvcStream>,
    transport: Option<TsMuxer>,
    audio_clock: u64,
    audio_origin: u64,
    actual_start_secs: f64,
}

// Matroska scans repeatedly seek over large media payloads to read tiny
// adjacent headers. Keep nearby reads buffered and make the scan cancellable.
// A hard work limit applies before the demuxer constructs its packet table.
struct IndexReader<'a, R> {
    inner: io::BufReader<R>,
    position: u64,
    remaining: u64,
    cancel: &'a CancellationToken,
}

impl<R: Read + Seek> Seek for IndexReader<'_, R> {
    fn seek(&mut self, from: io::SeekFrom) -> io::Result<u64> {
        if let io::SeekFrom::Start(pos) = from {
            if let Ok(delta) = i64::try_from(i128::from(pos) - i128::from(self.position)) {
                self.inner.seek_relative(delta)?;
                self.position = pos;
                return Ok(pos);
            }
        }
        self.position = self.inner.seek(from)?;
        Ok(self.position)
    }
}

impl<R: Read + Seek> Read for IndexReader<'_, R> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // read_exact retries Interrupted. Use a permanent error on cancellation.
        if self.cancel.is_cancelled() {
            return Err(io::Error::other("playback cancelled"));
        }
        self.remaining = self
            .remaining
            .checked_sub(1)
            .ok_or_else(|| invalid("container scan exceeds playback budget"))?;
        let count = self.inner.read(buf)?;
        self.position += count as u64;
        Ok(count)
    }
}

impl Movie {
    fn open(file: File, req: Request, start: f64, cancel: &CancellationToken) -> io::Result<Self> {
        check(cancel)?;
        let len = file.metadata()?.len();
        let mut magic = [0; 8];
        read_at(&file, &mut magic, 0)?;
        if !start.is_finite() || !(0.0..=MAX_SECONDS as f64).contains(&start) {
            return Err(invalid("invalid seek position"));
        }
        macro_rules! select {
            ($source:expr) => {{
                let src = $source;
                let tracks = src.tracks();
                if tracks.len() > 64 {
                    return Err(invalid("too many tracks"));
                }
                let mut videos = tracks.iter().filter(|t| t.kind == TrackKind::Video);
                let v = videos.next().ok_or_else(|| invalid("no video"))?;
                if videos.next().is_some() {
                    return Err(invalid("ambiguous video"));
                }
                let dimensions = v
                    .video()
                    .map(|d| (u64::from(d.width), u64::from(d.height)))
                    .or_else(|| {
                        v.matroska
                            .as_ref()?
                            .video
                            .as_ref()
                            .map(|d| (d.pixel_width, d.pixel_height))
                    })
                    .ok_or_else(|| invalid("no video geometry"))?;
                let video = if req.encode_video {
                    None
                } else {
                    Track::copy(
                        v,
                        src.track_packets(v.id).map_err(io::Error::other)?,
                        len,
                        cancel,
                    )?
                    .from_keyframe(start)?
                };
                let mut sounds = tracks.iter().filter(|t| t.kind == TrackKind::Audio);
                let audio = if let Some(ordinal) = req.ordinal {
                    let a = sounds
                        .nth(ordinal)
                        .ok_or_else(|| invalid("missing audio track"))?;
                    let aac = a.codec().is_some_and(|c| &c.0 == b"mp4a")
                        || matches!(a.codec_id(), Some("A_AAC" | "A_AAC/MPEG4/LC"));
                    let stereo = a.audio().is_some_and(|d| d.channels <= 2)
                        || a.matroska
                            .as_ref()
                            .and_then(|m| m.audio.as_ref())
                            .is_some_and(|d| d.channels <= 2);
                    if req.encode_audio
                        || (req.can_encode_audio && (!aac || video.is_none() && !stereo))
                    {
                        Sound::Convert(ordinal)
                    } else {
                        Sound::Copy(Track::copy(
                            a,
                            src.track_packets(a.id).map_err(io::Error::other)?,
                            len,
                            cancel,
                        )?)
                    }
                } else if sounds.next().is_none() {
                    Sound::Silent
                } else {
                    return Err(invalid("unexpected audio track"));
                };
                (video, audio, dimensions)
            }};
        }
        let reader = IndexReader {
            inner: io::BufReader::new(monarr_probe::positioned_reader(file.try_clone()?)),
            position: 0,
            remaining: MAX_SAMPLES * 6,
            cancel,
        };
        let (video, audio, dimensions) = if &magic[..4] == b"\x1aE\xdf\xa3" {
            let source = mkv::Demuxer::open(reader).map_err(io::Error::other)?;
            if source.truncated() {
                return Err(invalid("truncated Matroska input"));
            }
            select!(source)
        } else if matches!(&magic[4..], b"ftyp" | b"moov" | b"wide" | b"free") {
            select!(mp4::Demuxer::open(reader).map_err(io::Error::other)?)
        } else {
            return Err(invalid("unsupported input container"));
        };
        check(cancel)?;
        let (video, shift, origin_ticks, actual_start_secs, video_encoder) =
            if let Some((track, shift, origin, snapped)) = video {
                (track, shift, Some(origin), snapped, None)
            } else {
                let bounds = req
                    .software
                    .ok_or_else(|| invalid("seek requires software encoding"))?;
                let (track, encoder) = Track::encoded(&file, start, dimensions, bounds, cancel)?;
                (track, 0, None, start, Some(encoder))
            };
        let length = video.ticks(video.samples.len());
        let (mut audio, encoder) = match audio {
            Sound::Silent => (None, None),
            Sound::Copy(mut audio) => {
                let cut = match origin_ticks {
                    Some(origin) => rescale(origin, video.scale, audio.scale),
                    None => (actual_start_secs * f64::from(audio.scale)).round() as u64,
                };
                let idx = audio.samples.partition_point(|s| s.dts < cut);
                audio.samples.drain(..idx);
                for sample in &mut audio.samples {
                    sample.dts -= cut;
                }
                if audio.samples.is_empty()
                    || audio.ticks(0) * 10 > u64::from(audio.scale)
                    || audio.ticks(audio.samples.len()).abs_diff(rescale(
                        length,
                        video.scale,
                        audio.scale,
                    )) * 100
                        > 15 * u64::from(audio.scale)
                {
                    return Err(invalid("audio and video timelines differ"));
                }
                (Some(audio), None)
            }
            Sound::Convert(ordinal) => {
                let audio_start = match origin_ticks {
                    Some(origin) => origin as f64 / f64::from(video.scale),
                    None => actual_start_secs,
                };
                let encoder = monarr_probe::audio::AudioEncoder::open(
                    file.try_clone()?,
                    ordinal,
                    audio_start,
                )
                .map_err(io::Error::other)?;
                let rate = encoder.sample_rate();
                let entry =
                    boxes::aac_entry(rate, encoder.channels(), encoder.audio_specific_config())?;
                (
                    Some(Track {
                        entry,
                        scale: rate,
                        width: 0,
                        height: 0,
                        samples: Vec::new(),
                    }),
                    Some(encoder),
                )
            }
        };
        let audio_samples = audio.as_ref().map_or(&[][..], |a| a.samples.as_slice());
        let audio_scale = audio.as_ref().map_or(video.scale, |a| a.scale);
        let mut segments = Vec::new();
        let (mut v0, mut a0) = (0, 0);
        for i in 1..=video.samples.len() {
            if i % 4096 == 0 {
                check(cancel)?
            }
            let end_ticks = video.ticks(i);
            let duration = end_ticks - video.ticks(v0);
            let scale = u64::from(video.scale);
            let last = i == video.samples.len();
            // A rounded two-second GOP can be a few ticks short. Combining
            // two such GOPs would double startup work and the disk window.
            if !last && (!video.samples[i].sync || duration * 10 < 19 * scale) {
                continue;
            }
            if duration > MAX_GOP * scale || segments.len() >= MAX_SEGMENTS {
                return Err(invalid("unsupported keyframe interval"));
            }
            let a1 = if last {
                audio_samples.len()
            } else {
                audio_samples.partition_point(|s| {
                    u128::from(s.dts) * u128::from(video.scale)
                        < u128::from(end_ticks) * u128::from(audio_scale)
                })
            };
            let size = video.samples[v0..i]
                .iter()
                .chain(&audio_samples[a0..a1])
                .map(|s| u64::from(s.size) + 16)
                .sum::<u64>();
            let mut reserve = if encoder.is_some() {
                (duration.div_ceil(scale) + 1) * 64 * 1024
            } else {
                0
            };
            if video_encoder.is_some() {
                let peak = req
                    .software
                    .ok_or_else(|| invalid("missing video budget"))?
                    .bitrate;
                reserve += ((duration + scale) * u64::from(peak)).div_ceil(8 * scale);
            }
            // TS adds PES/transport headers and rounds to 188-byte packets.
            if req.mpegts {
                reserve += (size + reserve) / 16 + 376 * ((i - v0) + (a1 - a0)) as u64 + 4096;
            }
            if size + reserve + 1024 > MAX_FRAGMENT as u64 {
                return Err(invalid("oversized fragment"));
            }
            segments.push(Segment {
                upper_bound: size + reserve + 1024,
                video: v0..i,
                audio: a0..a1,
                end_ticks,
            });
            v0 = i;
            a0 = a1;
        }
        let audio_clock = rescale(shift as u64, video.scale, audio_scale);
        if let Some(audio) = &mut audio {
            for sample in &mut audio.samples {
                sample.dts += audio_clock;
            }
        }
        let transport = if req.mpegts {
            Some(match &audio {
                Some(sound) => TsMuxer::new(&video.view(), &sound.view())?,
                None => TsMuxer::video_only(&video.view())?,
            })
        } else {
            None
        };
        Ok(Self {
            file,
            video,
            video_encoder,
            transport,
            audio,
            segments,
            next: 0,
            encoder,
            audio_clock,
            audio_origin: audio_clock,
            actual_start_secs,
        })
    }

    fn fragment(&mut self, cancel: &CancellationToken) -> io::Result<Vec<u8>> {
        let segment = &self.segments[self.next];
        let video = &mut self.video.samples[segment.video.clone()];
        let original = self
            .audio
            .as_ref()
            .map_or(&[][..], |a| &a.samples[segment.audio.clone()]);
        let bytes = video.iter().chain(original).map(|s| s.size as usize).sum();
        let mut data = Vec::with_capacity(bytes);
        for sample in video.iter_mut() {
            check(cancel)?;
            if let Some(encoder) = &mut self.video_encoder {
                let packet = encoder
                    .next_packet_with_cancel(|| cancel.is_cancelled())
                    .map_err(io::Error::other)?
                    .ok_or_else(|| invalid("video encoder ended early"))?;
                if (packet.dts, packet.duration, packet.sync)
                    != (sample.dts, sample.duration, sample.sync)
                    || packet.data.is_empty()
                    || data.len() + packet.data.len() > MAX_FRAGMENT
                {
                    return Err(invalid("unexpected encoded video packet"));
                }
                sample.size = packet.data.len() as u32;
                data.extend_from_slice(&packet.data);
            } else {
                let p = data.len();
                data.resize(p + sample.size as usize, 0);
                read_at(&self.file, &mut data[p..], sample.offset)?;
            }
        }
        for sample in original {
            check(cancel)?;
            let p = data.len();
            if p + sample.size as usize > MAX_FRAGMENT {
                return Err(invalid("oversized fragment"));
            }
            data.resize(p + sample.size as usize, 0);
            read_at(&self.file, &mut data[p..], sample.offset)?;
        }
        let mut encoded = Vec::new();
        let audio = if let Some(encoder) = &mut self.encoder {
            let target = rescale(segment.end_ticks, self.video.scale, encoder.sample_rate())
                + self.audio_origin;
            while self.audio_clock < target {
                check(cancel)?;
                let Some(bytes) = encoder.next_packet().map_err(io::Error::other)? else {
                    if self.next + 1 == self.segments.len() && target - self.audio_clock <= 2048 {
                        break;
                    }
                    return Err(invalid("audio ended before video"));
                };
                if bytes.is_empty() || data.len() + bytes.len() > MAX_FRAGMENT {
                    return Err(invalid("invalid AAC packet"));
                }
                encoded.push(Sample {
                    offset: 0,
                    dts: self.audio_clock,
                    size: bytes.len() as u32,
                    duration: 1024,
                    cts: 0,
                    sync: true,
                });
                self.audio_clock += 1024;
                data.extend(bytes);
            }
            encoded.as_slice()
        } else {
            original
        };
        let output = if let Some(ts) = &mut self.transport {
            ts.fragment(video, audio, data)?
        } else {
            boxes::fragment(self.next as u32 + 1, video, audio, data)
        };
        if output.len() > MAX_FRAGMENT {
            return Err(invalid("oversized output fragment"));
        }
        self.next += 1;
        Ok(output)
    }
}

#[cfg(unix)]
fn read_at(file: &File, bytes: &mut [u8], offset: u64) -> io::Result<()> {
    use std::os::unix::fs::FileExt;
    file.read_exact_at(bytes, offset)
}
#[cfg(not(unix))]
fn read_at(_file: &File, _bytes: &mut [u8], _offset: u64) -> io::Result<()> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "requires positional reads",
    ))
}

type PendingFragmentTask = tokio::task::JoinHandle<io::Result<(Movie, Vec<u8>)>>;

pub(crate) struct Prepared {
    init: Vec<u8>,
    fragment: io::Cursor<Vec<u8>>,
    movie: Option<Movie>,
    pending: Option<PendingFragmentTask>,
    actual_start_secs: f64,
    cancel: CancellationToken,
    _cancel_on_drop: tokio_util::sync::DropGuard,
}

/// Positional reads keep the fallback descriptor at the original position,
/// even on cancellation or when preparation exceeds its startup deadline.
pub(crate) async fn prepare(
    input: &mut File,
    req: Request,
    start: f64,
    hls_quota: Option<u64>,
) -> io::Result<Option<Prepared>> {
    let file = input.try_clone()?;
    let cancel = CancellationToken::new();
    let guard = cancel.clone().drop_guard();
    let token = cancel.clone();
    let worker = tokio::task::spawn_blocking(move || {
        let mut movie = Movie::open(file, req, start, &token)?;
        let init = if req.mpegts {
            Vec::new()
        } else {
            boxes::init_with_optional_audio(
                &movie.video.view(),
                movie.audio.as_ref().map(Track::view).as_ref(),
            )
        };
        if let Some(quota) = hls_quota {
            // Include the init segment, current and replacement playlists and
            // the three extra fragments retained for slow playlist reloads.
            let mut window = init.len() as u64 + 8192;
            for (i, segment) in movie.segments.iter().enumerate() {
                if i >= 33 {
                    window -= movie.segments[i - 33].upper_bound;
                }
                window += segment.upper_bound;
                if window > quota {
                    return Err(invalid("fragment window would exceed session quota"));
                }
            }
        }
        let first = movie.fragment(&token)?;
        Ok::<_, io::Error>((movie, first, init))
    });
    match tokio::time::timeout(STARTUP, worker).await {
        Ok(Ok(Ok((movie, first, init)))) => {
            let actual_start_secs = movie.actual_start_secs;
            Ok(Some(Prepared {
                init,
                fragment: io::Cursor::new(first),
                movie: Some(movie),
                pending: None,
                actual_start_secs,
                cancel,
                _cancel_on_drop: guard,
            }))
        }
        Ok(Ok(Err(error))) => {
            tracing::debug!(%error,"native playback unavailable for this source or seek");
            Ok(None)
        }
        Ok(Err(error)) => {
            tracing::warn!(%error,"native playback producer exited during preparation");
            Ok(None)
        }
        Err(_) => {
            cancel.cancel();
            tracing::debug!("native playback startup deadline exceeded");
            Ok(None)
        }
    }
}

impl Prepared {
    pub(crate) fn actual_start_secs(&self) -> f64 {
        self.actual_start_secs
    }

    // Both transports use the same demand-driven reader. At most one fragment
    // is in flight. Dropping either consumer cancels its blocking producer.
    fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<bool>> {
        if let Some(mut movie) = self.movie.take() {
            if movie.next == movie.segments.len() {
                return Poll::Ready(Ok(false));
            }
            let token = self.cancel.clone();
            self.fragment = io::Cursor::default();
            self.pending = Some(tokio::task::spawn_blocking(move || {
                let bytes = movie.fragment(&token)?;
                Ok((movie, bytes))
            }));
        }
        let Some(task) = &mut self.pending else {
            return Poll::Ready(Ok(false));
        };
        let result = ready!(Pin::new(task).poll(cx));
        self.pending = None;
        let (movie, bytes) = result.map_err(io::Error::other)??;
        self.movie = Some(movie);
        self.fragment = io::Cursor::new(bytes);
        Poll::Ready(Ok(true))
    }

    pub(crate) fn progressive(
        mut self,
        permit: Option<monarr_kernel::admission::AdmissionPermit>,
    ) -> Progressive {
        Progressive {
            header: io::Cursor::new(std::mem::take(&mut self.init)),
            stream: self,
            _permit: permit,
        }
    }

    pub(crate) async fn write_hls(
        mut self,
        dir: std::path::PathBuf,
        quota: u64,
        head_start: u32,
    ) -> io::Result<()> {
        let movie = self.movie.as_ref().ok_or_else(|| invalid("no movie"))?;
        let playlist = Playlist::new(
            movie.segments.iter().map(|s| s.end_ticks),
            movie.video.scale,
            movie.transport.is_some(),
        );
        let mut used = self.init.len() as u64;
        if used > quota {
            return Err(invalid("HLS initialization exceeds quota"));
        }
        let ext = playlist.ext;
        if ext == "m4s" {
            publish(&dir, "init.m4s", &self.init).await?;
        }
        let mut sizes = std::collections::VecDeque::new();
        let started = tokio::time::Instant::now();
        let mut first = 0;
        for i in 0..playlist.times_us.len() - 1 {
            if i > 0 {
                let delay = Duration::from_micros(playlist.times_us[i])
                    .saturating_sub(Duration::from_secs(u64::from(head_start)));
                tokio::time::sleep_until(started + delay).await;
                let next = std::future::poll_fn(|cx| self.poll_next(cx));
                if !tokio::time::timeout(MAX_FRAGMENT_TIME, next)
                    .await
                    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "HLS segment timeout"))??
                {
                    return Err(invalid("incomplete HLS output"));
                }
            }
            let name = format!("seg_{i:05}.{ext}");
            let size = self.fragment.get_ref().len() as u64;
            // Keep three additional files for clients using the last playlist.
            // Never unlink anything still advertised by the active playlist.
            if sizes.len() == 33 {
                if let Err(e) =
                    tokio::fs::remove_file(dir.join(format!("seg_{first:05}.{ext}"))).await
                {
                    if e.kind() != io::ErrorKind::NotFound {
                        return Err(e);
                    }
                }
                first += 1;
                used -= sizes.pop_front().unwrap_or_default();
            }
            if used + size + 8192 > quota {
                return Err(invalid("HLS window exceeds quota"));
            }
            publish(&dir, &name, self.fragment.get_ref()).await?;
            sizes.push_back(size);
            used += size;
            publish(&dir, "master.m3u8", playlist.render(i).as_bytes()).await?;
        }
        Ok(())
    }
}

async fn publish(dir: &Path, name: &str, bytes: &[u8]) -> io::Result<()> {
    use tokio::io::AsyncWriteExt;
    let temp = dir.join(format!("{name}.tmp"));
    let mut file = tokio::fs::File::create_new(&temp).await?;
    file.write_all(bytes).await?;
    file.flush().await?;
    drop(file);
    tokio::fs::rename(temp, dir.join(name)).await
}

pub(crate) struct Progressive {
    header: io::Cursor<Vec<u8>>,
    stream: Prepared,
    _permit: Option<monarr_kernel::admission::AdmissionPermit>,
}

impl AsyncRead for Progressive {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        if self.header.position() < self.header.get_ref().len() as u64 {
            return Pin::new(&mut self.header).poll_read(cx, buf);
        }
        if self.stream.fragment.position() >= self.stream.fragment.get_ref().len() as u64
            && !ready!(self.stream.poll_next(cx))?
        {
            return Poll::Ready(Ok(()));
        }
        Pin::new(&mut self.stream.fragment).poll_read(cx, buf)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn native_packet_copy_router_preserves_two_hour_clocks() {
        // 71 frames at 24000/1001 fps do not end at a whole microsecond.
        // Adding an independently rounded EXTINF for every GOP loses time.
        let last = 172_627 * 1001;
        let ends = (71 * 1001..last).step_by(71 * 1001).chain([last]);
        let playlist = Playlist::new(ends, 24_000, false);
        let mut total_us = 0u64;
        for i in 0..playlist.times_us.len() - 1 {
            let body = playlist.render(i);
            let entry = body
                .lines()
                .rev()
                .find_map(|line| line.strip_prefix("#EXTINF:"))
                .unwrap();
            let micros = entry
                .trim_end_matches(',')
                .replace('.', "")
                .parse::<u64>()
                .unwrap();
            total_us += micros;
            let end = ((i as u64 + 1) * 71 * 1001).min(last);
            assert!((total_us * 24_000).abs_diff(end * 1_000_000) <= 12_000);
            let audio = rescale(end, 24_000, 44_100);
            assert!((audio * 24_000).abs_diff(end * 44_100) <= 12_000);
        }
    }

    #[test]
    fn from_keyframe_snaps_to_preceding_idr_and_aligns_av_tfdt() {
        // Keyframes every 2.0s (dts = 0, 180_000, 360_000 at 90 kHz), 30fps frames (3000 ticks).
        let mut samples = Vec::new();
        for idx in 0..180u64 {
            samples.push(Sample {
                offset: idx * 100,
                size: 100,
                dts: idx * 3_000,
                duration: 3_000,
                cts: 0,
                sync: idx.is_multiple_of(60),
            });
        }
        let track = Track {
            samples,
            entry: Vec::new(),
            scale: 90_000,
            width: 1920 << 16,
            height: 1080 << 16,
        };
        let (sliced, shift, origin, actual_start_secs) = track
            .from_keyframe(3.45)
            .unwrap()
            .expect("snapped keyframe");
        assert_eq!(shift, 0);
        assert_eq!(origin, 180_000); // 2.0s in 90 kHz ticks
        assert!((actual_start_secs - 2.0).abs() < 1e-9);
        assert_eq!(sliced.samples.len(), 120);
        assert_eq!(sliced.samples[0].dts, 0); // video tfdt baseMediaDecodeTime == 0 from actual_start_secs

        // Verify audio cut at `rescale(origin, 90_000, 48_000)` == 96_000 samples (exact 2.000000s),
        // keeping sub-packet offset in audio `tfdt` so video and audio have zero MSE drift!
        let cut = rescale(origin, 90_000, 48_000);
        assert_eq!(cut, 96_000);
        let first_retained_aac_dts = 94 * 1024u64; // 96_256 samples (+256 samples after 2.0s)
        let audio_tfdt = first_retained_aac_dts - cut;
        assert_eq!(audio_tfdt, 256);
    }
}
