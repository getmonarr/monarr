//! Verified local media or bounded HLS fragments -> MPEG-TS. One AVC program with AAC or Dolby sound.
//! Read from the handoff descriptor. Never resolve a path again after authorization.
use super::*;
use containr::{mkv, CodecConfig, Packet, Track};
use std::{
    io::{BufReader, Read},
    time::Duration,
};

use monarr_probe::transport::{timestamp_ticks, AdtsConfig, AvcPacketizer as Avc, TsWriter};

enum Media<R> {
    Movie(mp4::Demuxer<R>),
    Matroska(mkv::Demuxer<R>),
}

impl<R: Read + Seek> Media<R> {
    fn open(mut file: R) -> Result<Self> {
        let mut signature = [0u8; 4];
        file.rewind()?;
        file.read_exact(&mut signature)?;
        file.rewind()?;
        if signature == [0x1a, 0x45, 0xdf, 0xa3] {
            let input = mkv::Demuxer::open(file)?;
            if input.truncated() {
                return Err("truncated playout input".into());
            }
            Ok(Self::Matroska(input))
        } else {
            Ok(Self::Movie(mp4::Demuxer::open(file)?))
        }
    }
    fn tracks(&self) -> &[Track] {
        match self {
            Self::Movie(src) => src.tracks(),
            Self::Matroska(src) => src.tracks(),
        }
    }
    fn read(&mut self, packet: &Packet) -> Result<Vec<u8>> {
        let data = match self {
            Self::Movie(src) => src.read_packet(packet)?,
            Self::Matroska(src) => src.read_packet(packet)?,
        };
        if data.is_empty() || data.len() > MAX_ACCESS {
            return Err("invalid playout packet".into());
        }
        Ok(data)
    }
    fn cursor(&self, t: &Track, clock: Option<(u32, u64)>) -> Result<Cursor> {
        match self {
            Self::Movie(m) => Cursor::new(t, m.track_packets(t.id)?),
            Self::Matroska(m) => Cursor::from_mkv(t, m.track_packets(t.id)?, clock),
        }
    }
}

struct Cursor {
    packets: Box<dyn Iterator<Item = Result<Packet>> + Send>,
    scale: u32,
    media_time: i64,
    gap: i64,
    head: Option<(i64, i64, Packet)>,
    previous: Option<i64>,
}
impl Cursor {
    fn new(track: &Track, packets: mp4::TrackPackets) -> Result<Self> {
        if track.sample_entries.len() != 1
            || track.sample_count > MAX_SAMPLES
            || track.timebase.num != 1
            || track.timebase.den == 0
        {
            return Err("unsupported track timing".into());
        }
        let scale = track.timebase.den;
        let edits = &track.edit_list;
        let (media_time, gap) = match edits.entries.as_slice() {
            [] => (0, 0),
            [e] if e.media_rate == EditEntry::NORMAL_RATE && e.media_time >= 0 => (e.media_time, 0),
            [gap, e]
                if gap.is_empty()
                    && e.media_time >= 0
                    && e.media_rate == EditEntry::NORMAL_RATE
                    && edits.movie_timescale != 0
                    && gap.segment_duration <= 10 * u64::from(edits.movie_timescale) =>
            {
                (
                    e.media_time,
                    ticks(gap.segment_duration, edits.movie_timescale),
                )
            }
            _ => return Err("complex edit list".into()),
        };
        if timestamp_ticks(media_time, scale)?.abs_diff(gap) > 900000 {
            return Err("large edit offset".into());
        }
        let mut c = Self {
            packets: Box::new(packets.map(|p| Ok(p?))),
            scale,
            media_time,
            gap,
            head: None,
            previous: None,
        };
        c.advance()?;
        Ok(c)
    }
    /// Matroska carries presentation timestamps in decode order. Sorting
    /// timestamps alone (never packet bytes) yields the decoding cadence.
    /// Shift that cadence earlier just enough for the largest B-picture lag.
    /// For audio use exact sample counts after checking the rounded clock.
    fn from_mkv(t: &Track, packets: mkv::TrackPackets, clock: Option<(u32, u64)>) -> Result<Self> {
        let m = t.matroska.as_ref().ok_or("missing Matroska track")?;
        if !m.content_decoded
            || t.sample_count == 0
            || t.sample_count > MAX_SAMPLES
            || t.timebase.num == 0
            || t.timebase.den == 0
            || m.codec_delay > 2_000_000_000
        {
            return Err("unsupported Matroska track".into());
        }
        let delay = ticks(m.codec_delay, 1_000_000_000);
        let num = i128::from(t.timebase.num) * i128::from(CLOCK);
        let den = i128::from(t.timebase.den);
        let to_time = move |p: &Packet| -> Result<i64> {
            let at = i64::try_from((i128::from(p.pts) * num + den / 2).div_euclid(den))?;
            if at.unsigned_abs() > 7 * 86400 * 90000u64 || p.discard_padding.is_some_and(|v| v != 0)
            {
                return Err("unsupported Matroska timing".into());
            }
            Ok(at - delay)
        };
        let mut times = Vec::new();
        if let Some((rate, samples)) = clock {
            let mut first = None;
            for p in packets.clone() {
                let p = p?;
                let at = to_time(&p)?;
                let expected = *first.get_or_insert(at) + ticks(p.index * samples, rate);
                if at.abs_diff(expected) > 90 && !p.lace.is_some_and(|l| l.index > 0) {
                    return Err("discontinuous audio clock".into());
                }
                times.push(expected);
            }
        } else {
            for p in packets.clone() {
                times.push(to_time(&p?)?);
            }
            times.sort_unstable();
            if times
                .windows(2)
                .any(|p| p[1] - p[0] <= 0 || p[1] - p[0] > 90000)
            {
                return Err("invalid picture cadence".into());
            }
            let mut advance = 0;
            for (&dts, p) in times.iter().zip(packets.clone()) {
                advance = advance.max(dts - to_time(&p?)?);
            }
            if advance > 180000 {
                return Err("unrepresentable B-picture delay".into());
            }
            for v in &mut times {
                *v -= advance;
            }
        }
        let packets = packets.zip(times).map(move |(p, dts)| -> Result<Packet> {
            let mut p = p?;
            p.dts = Some(dts);
            p.pts = if clock.is_some() { dts } else { to_time(&p)? };
            Ok(p)
        });
        let mut cursor = Self {
            packets: Box::new(packets),
            scale: CLOCK,
            media_time: 0,
            gap: 0,
            head: None,
            previous: None,
        };
        cursor.advance()?;
        Ok(cursor)
    }
    fn advance(&mut self) -> Result<()> {
        self.previous = self.head.map(|(dts, _, _)| dts);
        self.head = if let Some(p) = self.packets.next() {
            let p = p?;
            if p.size as usize > MAX_ACCESS || p.size == 0 {
                return Err("invalid sample length".into());
            }
            let time = |n: i64| -> Result<i64> {
                let position = n.checked_sub(self.media_time).ok_or("invalid edit")?;
                let v = timestamp_ticks(position, self.scale)?;
                if v.unsigned_abs() > 7 * 86400 * 90000u64 {
                    return Err("timestamp limit".into());
                }
                Ok(v + self.gap)
            };
            let dts = time(p.dts.ok_or("missing decoder clock")?)?;
            if self.previous.is_some_and(|prev| dts <= prev) {
                return Err("non-increasing media clock".into());
            }
            Some((dts, time(p.pts)?, p))
        } else {
            None
        };
        Ok(())
    }
}
pub(crate) struct Playout<R = BufReader<File>> {
    media: Media<R>,
    video: Cursor,
    audio: Cursor,
    avc: Avc,
    aac: Option<AdtsConfig>,
    base: i64,
    start: i64,
    stop: i64,
    dolby: Option<AudioKind>,
    transport: TsWriter,
}
impl Playout {
    pub(crate) fn open(file: File, offset: u64, remaining: u64) -> Result<Self> {
        Self::from_media(Media::open(BufReader::new(file))?, offset, remaining)
    }
}

impl<R: Read + Seek> Playout<R> {
    fn from_media(media: Media<R>, offset: u64, remaining: u64) -> Result<Self> {
        if media.tracks().len() != 2 {
            return Err("expected exactly one video and one audio track".into());
        }
        let get = |kind| {
            media
                .tracks()
                .iter()
                .find(|t| t.kind == kind)
                .ok_or("missing track")
        };
        let v = get(TrackKind::Video)?;
        let a = get(TrackKind::Audio)?;
        let mut video = media.cursor(v, None)?;
        let avc = match (v.codec_id(), v.codec_config()) {
            (Some("V_MPEG4/ISO/AVC"), _) => Avc::parse(
                v.matroska
                    .as_ref()
                    .and_then(|m| m.codec_private.as_deref())
                    .ok_or("missing AVC configuration")?,
            )?,
            (_, Some(CodecConfig::Avc(config)))
                if v.codec().is_some_and(|codec| codec.0 == *b"avc1") =>
            {
                Avc::parse(config)?
            }
            _ => return Err("expected AVC".into()),
        };
        let (aac, dolby) = match (
            a.codec_id(),
            a.codec().map(|f| f.0).as_ref(),
            a.codec_config(),
        ) {
            (Some("A_AAC"), _, _) => (
                Some(AdtsConfig::from_asc(
                    a.matroska
                        .as_ref()
                        .and_then(|m| m.codec_private.as_deref())
                        .ok_or("missing AAC configuration")?,
                )?),
                None,
            ),
            (_, Some(b"mp4a"), Some(CodecConfig::Esds(config))) => {
                (Some(AdtsConfig::parse(config)?), None)
            }
            (Some("A_AC3"), _, _) | (_, Some(b"ac-3"), _) => (None, Some(AudioKind::Ac3)),
            (Some("A_EAC3"), _, _) | (_, Some(b"ec-3"), _) => (None, Some(AudioKind::Eac3)),
            _ => return Err("unsupported audio stream".into()),
        };
        let rate = if let Some(m) = &a.matroska {
            m.audio
                .as_ref()
                .ok_or("no audio timing")?
                .sampling_frequency as u32
        } else {
            a.timebase.den
        };
        if !(8000..=96000).contains(&rate) || aac.is_some_and(|a| a.rate() != rate) {
            return Err("inconsistent audio timescale".into());
        }
        let mut audio = media.cursor(a, Some((rate, if dolby.is_some() { 1536 } else { 1024 })))?;
        let start = i64::try_from(offset)?
            .checked_mul(90000)
            .ok_or("offset overflow")?;
        let stop = if remaining == 0 {
            i64::MAX
        } else {
            start
                .checked_add(
                    i64::try_from(remaining)?
                        .checked_mul(90000)
                        .ok_or("duration overflow")?,
                )
                .ok_or("duration overflow")?
        };
        if offset > 0 {
            let mut first = None;
            while let Some((_, pts, p)) = video.head {
                if p.sync {
                    if pts > start {
                        break;
                    }
                    first = Some(p.index);
                }
                video.advance()?;
            }
            video = media.cursor(v, None)?;
            let index = first.ok_or("no suitable sync point")?;
            while video.head.is_some_and(|(_, _, p)| p.index < index) {
                video.advance()?;
            }
            let (_, pts, _) = video.head.ok_or("missing video")?;
            if pts < start - 5 * 90000 {
                return Err("large sync preroll".into());
            }
            while audio.head.is_some_and(|(_, p, _)| p < pts) {
                audio.advance()?
            }
        }
        let (dts, _, frame) = video.head.ok_or("empty video")?;
        if !frame.sync {
            return Err("no initial sync sample".into());
        }
        let language = match a.language {
            containr::Language::Iso639(code) => Some(code),
            _ => None,
        };
        let base = dts.min(audio.head.ok_or("empty audio")?.0);
        Ok(Self {
            media,
            video,
            audio,
            avc,
            aac,
            base,
            start,
            stop,
            dolby,
            transport: TsWriter::new(language, dolby.map(|d| d == AudioKind::Eac3)),
        })
    }

    pub(crate) fn next_chunk(&mut self) -> Result<Option<(Duration, Vec<u8>)>> {
        let mut out = Vec::new();
        let mut first = None;
        loop {
            let v = self.video.head.filter(|(dts, _, _)| *dts < self.stop);
            let a = self.audio.head.filter(|(dts, _, _)| *dts < self.stop);
            let video = match (v, a) {
                (Some(x), Some(y)) => x.0 <= y.0,
                (None, None) => break,
                _ => v.is_some(),
            };
            let (dts, pts, packet) = if video { v } else { a }.ok_or("missing sample")?;
            if out.len() >= 32768 || first.is_some_and(|t| dts - t >= 4500) {
                break;
            }
            first.get_or_insert(dts);
            let data = self.media.read(&packet)?;
            let payload = if video {
                self.video.advance()?;
                self.avc.annex_b(&data, packet.sync)?
            } else {
                self.audio.advance()?;
                if let Some(aac) = self.aac {
                    aac.adts(&data)?
                } else {
                    let kind = self.dolby.ok_or("no Dolby description")?;
                    let (_, _, len) = Sound::frame(kind, &data)?;
                    if len != data.len() {
                        return Err("unexpected Dolby packet".into());
                    }
                    data
                }
            };
            let decode = u64::try_from(dts - self.base)?;
            let presentation = u64::try_from(pts - self.base)?;
            self.transport
                .write(&mut out, video, packet.sync, decode, presentation, &payload)?;
        }
        Ok(first.map(|dts| {
            (
                Duration::from_micros(micros(0, (dts - self.start).max(0), CLOCK) as u64),
                out,
            )
        }))
    }
}

/// A clear, multiplexed HLS fMP4 rendition. The first segment establishes
/// the timestamp origin. All later ones keep it and the same PID counters.
pub(crate) struct FragmentedHls {
    init: Vec<u8>,
    timeline: Option<(i64, [i64; 2], TsWriter)>,
}

impl FragmentedHls {
    pub(crate) const MAX_INIT: usize = 1024 * 1024;
    pub(crate) const MAX_MEDIA: usize = 16 * 1024 * 1024;

    pub(crate) fn new(init: Vec<u8>) -> Result<Self> {
        if init.is_empty() || init.len() > Self::MAX_INIT {
            return Err("invalid HLS initialization length".into());
        }
        let input = mp4::Demuxer::open(std::io::Cursor::new(&init))?;
        let tracks = input.tracks();
        if tracks.len() != 2
            || tracks
                .iter()
                .any(|t| t.sample_count != 0 || t.sample_entries.len() != 1)
        {
            return Err("unsupported HLS initialization".into());
        }
        Ok(Self {
            init,
            timeline: None,
        })
    }

    pub(crate) fn push(&mut self, data: &[u8]) -> Result<Vec<u8>> {
        if data.is_empty() || data.len() > Self::MAX_MEDIA {
            return Err("invalid HLS segment length".into());
        }
        let mut segment = Vec::with_capacity(self.init.len() + data.len());
        segment.extend_from_slice(&self.init);
        segment.extend_from_slice(data);
        let media = Media::Movie(mp4::Demuxer::open(std::io::Cursor::new(segment))?);
        if media.tracks().iter().any(|t| t.sample_count > 65536) {
            return Err("excessive HLS packet count".into());
        }
        let mut player = Playout::from_media(media, 0, 0)?;
        let first = [
            player.video.head.ok_or("empty HLS video")?.0,
            player.audio.head.ok_or("empty HLS audio")?.0,
        ];
        if first[0].abs_diff(first[1]) > 2 * u64::from(CLOCK) {
            return Err("misaligned HLS tracks".into());
        }
        if let Some((origin, previous, writer)) = self.timeline.take() {
            if first
                .into_iter()
                .zip(previous)
                .any(|(next, prev)| !(1..=i64::from(CLOCK)).contains(&(next - prev)))
            {
                return Err("discontinuous HLS decode clock".into());
            }
            player.base = origin;
            player.transport = writer;
        }
        let mut out = Vec::with_capacity(data.len());
        while let Some((_, chunk)) = player.next_chunk()? {
            if out.len() + chunk.len() > Self::MAX_MEDIA {
                return Err("HLS transport segment limit".into());
            }
            out.extend_from_slice(&chunk);
        }
        let last = [
            player.video.previous.ok_or("no HLS picture")?,
            player.audio.previous.ok_or("no HLS sound")?,
        ];
        self.timeline = Some((player.base, last, player.transport));
        Ok(out)
    }
}

#[cfg(unix)]
pub(crate) enum Tune {
    Transport(Box<Playout>),
    Browser(Box<live::LocalWeb>),
}

#[cfg(unix)]
impl Tune {
    pub(crate) fn open(file: File, offset: u64, remaining: u64, transcode: bool) -> Result<Self> {
        if transcode {
            Ok(Self::Browser(Box::new(live::LocalWeb::open(
                file, offset, remaining,
            )?)))
        } else {
            Ok(Self::Transport(Box::new(Playout::open(
                file, offset, remaining,
            )?)))
        }
    }
    pub(crate) fn next_chunk(&mut self) -> Result<Option<(Duration, Vec<u8>)>> {
        match self {
            Self::Transport(player) => player.next_chunk(),
            Self::Browser(player) => player.next_chunk(),
        }
    }
}
