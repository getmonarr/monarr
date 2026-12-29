//! Bounded, clear, single-program MPEG transport. No network or process access.
//! Packet-copy only. Unrepresentable tracks, partial data or timing changes
//! abort the attempt before publication so the retained TS remains available.
mod audio;
mod demux;
use audio::{AudioKind, Sound};
pub(crate) mod live;
pub(crate) mod playout;

use containr::{mp4, EditEntry, EditList, TrackKind};
use std::{
    fs::File,
    io::{BufReader, Seek},
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
const CLOCK: u32 = 90_000;
const MAX_ACCESS: usize = 8 * 1024 * 1024;
const MAX_SAMPLES: u64 = 1_000_000;
use monarr_probe::transport::{crc, RATES};

fn ticks(samples: u64, rate: u32) -> i64 {
    ((u128::from(samples) * u128::from(CLOCK) + u128::from(rate / 2)) / u128::from(rate)) as i64
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
struct Aac {
    frequency: u8,
    channels: u8,
}

impl Aac {
    fn rate(self) -> u32 {
        RATES[self.frequency as usize]
    }
    fn asc(self) -> [u8; 2] {
        let asc = 0x1000 | (u16::from(self.frequency) << 7) | (u16::from(self.channels) << 3);
        asc.to_be_bytes()
    }
    fn spec(self) -> mp4::TrackSpec {
        // ES_Descriptor with one AAC-LC AudioSpecificConfig and no dependencies.
        let [a, b] = self.asc();
        let config = vec![
            0, 0, 0, 0, 3, 25, 0, 2, 0, 4, 17, 0x40, 0x15, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 5, 2,
            a, b, 6, 1, 2,
        ];
        mp4::TrackSpec::new(
            TrackKind::Audio,
            self.rate(),
            mp4::SampleEntrySpec::Audio {
                codec: mp4::AudioCodec::Aac,
                config,
                channels: u16::from(self.channels),
                sample_rate: self.rate(),
            },
        )
    }
}

#[derive(Default, PartialEq, Eq)]
struct Program {
    video: Option<(Vec<u8>, u16, u16)>,
    audio: Option<Sound>,
    language: Option<[u8; 3]>,
    video_start: i64,
    audio_start: i64,
    last_video: i64,
    last_presentation: i64,
    video_delta: u32,
    video_samples: u64,
    audio_samples: u64,
}

fn delay(track: &mut mp4::TrackSpec, offset: i64, duration: i64) -> Result<()> {
    if offset == 0 {
        return Ok(());
    }
    if !(1..=180000).contains(&offset) {
        return Err("DVR tracks out of alignment".into());
    }
    track.edit_list = EditList {
        movie_timescale: CLOCK,
        entries: vec![
            EditEntry {
                segment_duration: offset as u64,
                media_time: EditEntry::EMPTY_MEDIA_TIME,
                media_rate: EditEntry::NORMAL_RATE,
            },
            EditEntry {
                segment_duration: duration.try_into()?,
                media_time: 0,
                media_rate: EditEntry::NORMAL_RATE,
            },
        ],
    };
    Ok(())
}

/// Discover track configurations and timeline bounds without buffering the
/// recording. Rewind that same descriptor for streaming packet publication.
pub(crate) fn remux(
    input: File,
    mut output: File,
    mkv: bool,
    cancelled: impl Fn() -> bool,
) -> Result<()> {
    let initial = input.metadata()?;
    let mut reader = BufReader::with_capacity(188 * 512, input);
    // A B picture can appear after its future reference picture. Keep
    // only the bounded list of presentation timestamps to recover actual
    // display durations for Matroska, independent of packet write order.
    let mut presentation = Vec::new();
    let layout = demux::scan(&mut reader, &cancelled, |codec, packet| {
        if mkv && codec.is_none() {
            presentation.push(packet.pts);
        }
        Ok(())
    })?;
    reader.rewind()?;
    if layout.video_start.abs_diff(layout.audio_start) > 2 * u64::from(CLOCK) {
        return Err("DVR tracks out of alignment".into());
    }
    let actual = if mkv {
        presentation.sort_unstable();
        if presentation.windows(2).any(|p| p[0] == p[1]) {
            return Err("duplicate picture presentation timestamps".into());
        }
        matroska(&mut reader, &mut output, &layout, &presentation, &cancelled)?
    } else {
        movie(&mut reader, &mut output, &layout, &cancelled)?
    };
    let latest = reader.get_ref().metadata()?;
    if actual != layout
        || initial.len() != latest.len()
        || initial.modified()? != latest.modified()?
        || cancelled()
    {
        return Err("DVR capture changed or interrupted".into());
    }
    output.sync_all()?;
    Ok(())
}

fn movie(
    reader: &mut BufReader<File>,
    output: &mut File,
    layout: &Program,
    cancelled: &impl Fn() -> bool,
) -> Result<Program> {
    let (config, width, height) = layout.video.as_ref().ok_or("no DVR video")?;
    let audio = layout.audio.ok_or("no DVR audio")?;
    let base = layout.video_start.min(layout.audio_start);
    let mut v = mp4::TrackSpec::new(
        TrackKind::Video,
        CLOCK,
        mp4::SampleEntrySpec::Visual {
            codec: mp4::VisualCodec::Avc,
            config: config.clone(),
            width: *width,
            height: *height,
        },
    );
    v.display_width = u32::from(*width) << 16;
    v.display_height = u32::from(*height) << 16;
    v.default_duration = Some(layout.video_delta);
    let mut a = audio.spec();
    if let Some(code) = layout.language {
        a.language = containr::Language::Iso639(code);
    }
    delay(
        &mut v,
        layout.video_start - base,
        layout.last_presentation + i64::from(layout.video_delta),
    )?;
    delay(
        &mut a,
        layout.audio_start - base,
        ticks(layout.audio_samples * audio.samples(), audio.rate()),
    )?;
    let mut mux = mp4::Muxer::new(
        output,
        mp4::MuxOptions {
            movie_timescale: CLOCK,
            ..Default::default()
        },
    )?;
    let video = mux.add_track(v)?;
    let sound = mux.add_track(a)?;
    let actual = demux::scan(reader, cancelled, |codec, packet| {
        mux.write_packet(if codec.is_none() { video } else { sound }, packet)?;
        Ok(())
    })?;
    mux.finish()?;
    Ok(actual)
}

// Keep the initial 90 kHz offset and exact sample position as a single
// fraction until writing a microsecond timestamp. Durations are differences
// between absolute boundaries, including for non-integral frame periods.
fn micros(start: i64, position: i64, rate: u32) -> i64 {
    let denominator = i128::from(CLOCK) * i128::from(rate);
    let numerator = i128::from(start) * i128::from(rate) + i128::from(position) * i128::from(CLOCK);
    ((numerator * 1_000_000 + denominator / 2).div_euclid(denominator)) as i64
}

/// Write directly into the guarded MKV file so no intermediate MP4 or decoded
/// payload needs to reside on disk. A video's decode order is the write order.
fn matroska(
    reader: &mut BufReader<File>,
    output: &mut File,
    layout: &Program,
    presentation: &[i64],
    cancelled: &impl Fn() -> bool,
) -> Result<Program> {
    use containr::{
        matroska::{DisplayUnit, MatroskaAudio, MatroskaVideo},
        mkv, Timebase,
    };
    let (config, w, h) = layout.video.as_ref().ok_or("no DVR video")?;
    let audio = layout.audio.ok_or("no DVR audio")?;
    let base = layout.video_start.min(layout.audio_start);
    let timebase = Timebase {
        num: 1,
        den: 1_000_000,
    };
    let mut video = mkv::TrackSpec::new(TrackKind::Video, "V_MPEG4/ISO/AVC", timebase);
    video.matroska.codec_private = Some(config.clone());
    video.matroska.video = Some(MatroskaVideo {
        pixel_width: u64::from(*w),
        pixel_height: u64::from(*h),
        display_width: None,
        display_height: None,
        display_unit: DisplayUnit::Pixels,
        crop: [0; 4],
        interlaced: 0,
        projection: None,
        colour: None,
        extra: Vec::new(),
    });
    let mut sound = mkv::TrackSpec::new(TrackKind::Audio, audio.mkv_codec(), timebase);
    if let Sound::Aac(aac) = audio {
        sound.matroska.codec_private = Some(aac.asc().to_vec());
    }
    if let Some(language) = layout.language {
        sound.matroska.language = std::str::from_utf8(&language)?.to_owned();
    }
    sound.matroska.audio = Some(MatroskaAudio {
        sampling_frequency: f64::from(audio.rate()),
        output_sampling_frequency: None,
        channels: u64::from(audio.channels()),
        bit_depth: None,
        extra: Vec::new(),
    });
    let mut mux = mkv::Muxer::new(
        output,
        mkv::MkvOptions {
            timestamp_scale: 1_000,
            ..Default::default()
        },
    )?;
    let v = mux.add_track(video)?;
    let a = mux.add_track(sound)?;
    let actual = demux::scan(reader, cancelled, |codec, packet| {
        let (id, pts, duration) = if let Some(source) = codec {
            let start = layout.audio_start - base;
            let pts = micros(start, packet.pts, source.rate());
            let end = micros(start, packet.pts + source.samples() as i64, source.rate());
            (a, pts, Some((end - pts).max(1) as u64))
        } else {
            let start = layout.video_start - base;
            let index = presentation
                .binary_search(&packet.pts)
                .map_err(|_| "changed presentation time")?;
            let next = presentation
                .get(index + 1)
                .copied()
                .unwrap_or(packet.pts + i64::from(layout.video_delta));
            let pts = micros(start, packet.pts, CLOCK);
            let end = micros(start, next, CLOCK);
            (v, pts, Some((end - pts) as u64))
        };
        mux.write_packet(
            id,
            &mkv::PacketIn {
                data: packet.data,
                pts,
                duration,
                sync: packet.sync,
                discardable: false,
                discard_padding: None,
            },
        )?;
        Ok(())
    })?;
    mux.finish()?;
    Ok(actual)
}
