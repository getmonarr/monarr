//! Bounded offline decoders. All inputs are local, regular files.
use std::{
    fs::File,
    io::{self, Read, Seek, Write},
    path::Path,
};
use symphonia::core::{
    audio::SampleBuffer,
    codecs::{DecoderOptions, CODEC_TYPE_NULL},
    errors::Error,
    formats::FormatOptions,
    io::MediaSourceStream,
    probe::Hint,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[derive(Clone, Copy)]
enum Track {
    Audio(usize),
    Absolute(usize),
}

/// Stream mono samples into a bounded sink. Refuse missing tracks and timestamp
/// discontinuities rather than compressing silence and shifting captions.
fn mono(
    path: &Path,
    track: Track,
    hz: u32,
    limit: u64,
    mut put: impl FnMut(i16) -> Result<()>,
    cancel: impl Fn() -> bool,
) -> Result<u64> {
    decode(
        path,
        track,
        limit,
        Sink::Mono {
            hz,
            phase: 0,
            sum: 0.,
            put: &mut put,
        },
        cancel,
    )
}

/// Stream every channel of the first audio track at its original sample rate.
/// Consumers must discard all partial output on error. The limit counts bytes.
pub fn original_s32(
    path: &Path,
    rate: u32,
    channels: u32,
    limit: u64,
    mut put: impl FnMut(&[u8]),
    cancel: impl Fn() -> bool,
) -> Result<u64> {
    decode(
        path,
        Track::Audio(0),
        limit,
        Sink::Original {
            rate,
            channels,
            put: &mut put,
        },
        cancel,
    )
}

// Both containers use an absolute 48 kHz sample clock for Opus. A single
// MP4 edit may express the end on a coarser clock than the final packet.
fn opus_bounds(track: &containr::Track, channels: u32) -> Result<(usize, Option<i64>)> {
    let Some(mkv) = track.matroska.as_ref() else {
        let skip = crate::audio::mp4_opus_pre_skip(track, channels)?;
        let [edit] = track.edit_list.entries.as_slice() else {
            return Err("expected one MP4 Opus edit".into());
        };
        let timescale = track.edit_list.movie_timescale;
        if edit.media_rate != 65536
            || timescale == 0
            || edit.media_time < 0
            || crate::clock::rescale(edit.media_time, track.timebase, 48_000)? != i64::from(skip)
        {
            return Err("ambiguous MP4 Opus priming".into());
        }
        let length = crate::clock::rescale(
            i64::try_from(edit.segment_duration)?,
            containr::Timebase::from_timescale(timescale),
            48_000,
        )?;
        let end = length.checked_add(i64::from(skip)).ok_or("edit overflow")?;
        let media_end = crate::clock::rescale(
            i64::try_from(track.duration.ok_or("missing Opus duration")?)?,
            track.timebase,
            48_000,
        )?;
        let tick = 48_000u64.div_ceil(u64::from(timescale)).min(48);
        if length == 0 || media_end.abs_diff(end) > tick {
            return Err("ambiguous MP4 Opus duration".into());
        }
        return Ok((usize::from(skip), Some(end.min(media_end))));
    };
    let audio = mkv.audio.as_ref().ok_or("missing Opus audio")?;
    let head = mkv.codec_private.as_deref().ok_or("missing OpusHead")?;
    if track.codec_id() != Some("A_OPUS")
        || audio.channels != u64::from(channels)
        || head.len() != 19
        || !head.starts_with(b"OpusHead\x01")
        || u32::from(head[9]) != channels
        || head[16..] != [0, 0, 0]
    {
        return Err("unsupported Opus mapping or gain".into());
    }
    let skip = usize::from(u16::from_le_bytes([head[10], head[11]]));
    if mkv
        .codec_delay
        .abs_diff((skip as u64 * 1_000_000_000 + 24_000) / 48_000)
        > 1
    {
        return Err("inconsistent Opus pre-skip".into());
    }
    Ok((skip, None))
}

mod surround;

// A listening receipt covers raw track samples. Playback's stereo conversion
// can insert leading silence to align an initial PTS, or mix channels.
fn packet_original(
    file: File,
    index: usize,
    rate: u32,
    channels: u32,
    limit: u64,
    put: &mut dyn FnMut(&[u8]),
    cancel: impl Fn() -> bool,
) -> Result<u64> {
    let mut input = crate::input::Input::open(file)?;
    let track = input.tracks().get(index).ok_or("missing audio track")?;
    if matches!(track.codec_id(), Some("A_AC3" | "A_EAC3" | "A_DTS"))
        || matches!(
            track.codec().map(|c| c.0).as_ref(),
            Some(b"ac-3" | b"ec-3" | b"dtsc")
        )
    {
        return surround::original_s32(input, index, rate, channels, limit, put, cancel);
    }
    if rate != 48_000 {
        return Err("expected a 48 kHz Opus clock".into());
    }
    let (mut skip, mp4_end) = opus_bounds(track, channels)?;
    let duration = track.duration;
    let layout = match channels {
        1 => opus1::Channels::Mono,
        2 => opus1::Channels::Stereo,
        _ => return Err("unsupported Opus layout".into()),
    };
    let mut decoder = opus1::OpusDecoder::new(opus1::SampleRate::Hz48000, layout)?;
    let mut samples = vec![0f32; 5760 * layout.count()];
    let mut pcm = Vec::with_capacity(samples.len() * 4);
    let mut count = 0u64;
    let mut next_clock = mp4_end.map(|_| 0);
    let timebase = track.timebase;
    let mut packets = input.packets(track.id)?.peekable();
    while let Some(packet) = packets.next().transpose()? {
        if cancel() {
            return Err("cancelled".into());
        }
        let clock = crate::clock::rescale(packet.pts, timebase, rate)?;
        let expected = next_clock.unwrap_or(clock);
        if packet.lace.is_some()
            || !(1..=1_048_576).contains(&packet.size)
            || clock.abs_diff(expected) > 96
            || (mp4_end.is_some()
                && (clock != expected
                    || packet.description_index != 1
                    || packet.dts != Some(packet.pts)
                    || packet.discard_padding.is_some()))
        {
            return Err("ambiguous Opus frame or clock".into());
        }
        let data = input.read(&packet)?;
        let frames = decoder.decode(&data, 5760, &mut samples)?;
        next_clock = Some(
            expected
                .checked_add(frames as i64)
                .ok_or("audio clock overflow")?,
        );
        let discard = if let Some(end) = mp4_end {
            if packets.peek().is_none() {
                let ticks = packet.duration.ok_or("missing Opus packet duration")?;
                if u64::try_from(packet.pts)?.checked_add(ticks) != duration {
                    return Err("incomplete MP4 Opus track".into());
                }
                let keep = usize::try_from(end.checked_sub(clock).ok_or("Opus clock overflow")?)?;
                frames.checked_sub(keep).ok_or("short MP4 Opus packet")?
            } else {
                0
            }
        } else {
            match packet.discard_padding {
                None | Some(0) => 0,
                Some(ns @ 1..=120_000_000) if packets.peek().is_none() => {
                    ((ns * 48_000 + 500_000_000) / 1_000_000_000) as usize
                }
                _ => return Err("ambiguous Opus padding".into()),
            }
        };
        let start = skip.min(frames);
        skip -= start;
        let end = frames
            .checked_sub(discard)
            .filter(|n| *n >= start)
            .ok_or("invalid Opus padding")?;
        let sound = &samples[start * layout.count()..end * layout.count()];
        count = count
            .checked_add(sound.len() as u64 * 4)
            .filter(|n| *n <= limit)
            .ok_or("audio byte limit")?;
        pcm.clear();
        for &sample in sound {
            if !sample.is_finite() {
                return Err("invalid Opus sample".into());
            }
            pcm.extend_from_slice(&((sample * 2147483648.).round() as i32).to_le_bytes());
        }
        put(&pcm);
    }
    if count == 0 || skip != 0 {
        return Err("empty or incomplete Opus audio".into());
    }
    Ok(count)
}

#[test]
fn speech_opus_mp4_uses_edits_once_across_different_clocks() {
    use containr::{mp4, EditEntry, EditList, TrackKind};
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("speech.mp4");
    let mut mux = mp4::Muxer::new(
        File::create_new(&path).unwrap(),
        mp4::MuxOptions {
            movie_timescale: 1000,
            ..Default::default()
        },
    )
    .unwrap();
    let mut audio = mp4::TrackSpec::new(
        TrackKind::Audio,
        16_000,
        mp4::SampleEntrySpec::Audio {
            codec: mp4::AudioCodec::Opus,
            config: vec![0, 1, 1, 56, 0, 0, 62, 128, 0, 0, 0],
            channels: 1,
            sample_rate: 48_000,
        },
    );
    audio.edit_list = EditList {
        movie_timescale: 1000,
        entries: vec![EditEntry {
            media_time: 104, // 312 priming samples at 48 kHz.
            media_rate: 65536,
            segment_duration: 27,
        }],
    };
    let id = mux.add_track(audio).unwrap();
    for (pts, duration) in [(0, 320), (320, 216)] {
        mux.write_packet(
            id,
            &mp4::PacketIn {
                data: &[0xf8, 0xff, 0xfe], // 20 ms of Opus silence
                pts,
                dts: pts,
                duration: Some(duration),
                sync: true,
            },
        )
        .unwrap();
    }
    drop(mux.finish().unwrap());
    let bytes = original_s32(&path, 48_000, 1, 10_000, |_| {}, || false).unwrap();
    assert_eq!(bytes, 27 * 48 * 4);
    assert_eq!(speech_prefix(&path, 1, || false).unwrap().len(), 27 * 16);
}

enum Sink<'a> {
    Mono {
        hz: u32,
        phase: u32,
        sum: f64,
        put: &'a mut dyn FnMut(i16) -> Result<()>,
    },
    Original {
        rate: u32,
        channels: u32,
        put: &'a mut dyn FnMut(&[u8]),
    },
}

impl Sink<'_> {
    fn resample(&mut self, value: f64, rate: u32, count: &mut u64, limit: u64) -> Result<bool> {
        let Self::Mono {
            hz,
            phase,
            sum,
            put,
        } = self
        else {
            return Err("original channels unavailable".into());
        };
        if !value.is_finite() {
            return Err("non-finite audio sample".into());
        }
        // Weighted box resampling. Carry fractional samples across packets.
        let mut left = *hz;
        while left > 0 {
            let take = left.min(rate - *phase);
            *sum += value * f64::from(take);
            left -= take;
            *phase += take;
            if *phase == rate {
                if *count == limit {
                    return Ok(true);
                }
                put((*sum * 32768. / f64::from(rate)).round() as i16)?;
                *count += 1;
                *sum = 0.;
                *phase = 0;
            }
        }

        Ok(false)
    }
}

fn decode(
    path: &Path,
    track: Track,
    limit: u64,
    mut sink: Sink<'_>,
    cancel: impl Fn() -> bool,
) -> Result<u64> {
    let mut file = super::regular_file_nofollow(path)?.ok_or("expected regular input")?;
    // Read edit information on the same file handle as the decoder. MP4 AAC
    // usually has priming samples at the start and padding in the final packet.
    let mut ext = path
        .extension()
        .and_then(|s| s.to_str())
        .unwrap_or_default()
        .to_ascii_lowercase();
    // YouTube validation also opens private remux files before publication.
    if ext == "part" {
        let mut signature = [0; 8];
        file.read_exact(&mut signature)?;
        file.rewind()?;
        if signature[..4] == [0x1a, 0x45, 0xdf, 0xa3] {
            ext = "mkv".into()
        } else if &signature[4..] == b"ftyp" {
            ext = "mp4".into()
        } else {
            return Err("unsupported staged audio container".into());
        }
    }
    let mkv = matches!(ext.as_str(), "mkv" | "webm" | "mka");
    let mut start = 0u64;
    let mut stop = None;
    let mut media_rate = None;
    let mut container_id = None;
    let mut track_count = None;
    let mut stereo_ordinal = None;
    let index = if matches!(ext.as_str(), "mp4" | "mov" | "m4a" | "m4v" | "m4b") || mkv {
        let mut choose = |tracks: &[containr::Track]| -> Result<usize> {
            let n = match track {
                Track::Absolute(n) => n,
                Track::Audio(n) => {
                    tracks
                        .iter()
                        .enumerate()
                        .filter(|(_, t)| t.kind == containr::TrackKind::Audio)
                        .nth(n)
                        .ok_or("missing audio")?
                        .0
                }
            };
            if tracks
                .get(n)
                .is_none_or(|t| t.kind != containr::TrackKind::Audio)
            {
                return Err("expected an audio track".into());
            }
            let selected = &tracks[n];
            // Preserve all channels for raw listening receipts. Playback
            // and speech can use the clock-aware Matroska stereo decoder.
            let block_audio = !matches!(&sink, Sink::Original { .. })
                && matches!(
                    selected.codec_id(),
                    Some("A_FLAC" | "A_MPEG/L3" | "A_PCM/INT/LIT")
                );
            if block_audio
                || matches!(
                    selected.codec_id(),
                    Some("A_AC3" | "A_EAC3" | "A_DTS" | "A_OPUS")
                )
                || matches!(
                    selected.codec().map(|c| c.0).as_ref(),
                    Some(b"ac-3" | b"ec-3" | b"dtsc" | b"Opus")
                )
            {
                stereo_ordinal = Some(
                    tracks[..n]
                        .iter()
                        .filter(|t| t.kind == containr::TrackKind::Audio)
                        .count(),
                );
            }
            Ok(n)
        };
        if mkv {
            let src = containr::mkv::Demuxer::open(&mut file)?;
            let n = choose(src.tracks())?;
            container_id = Some(src.tracks()[n].id);
            track_count = Some(src.tracks().len());
            n
        } else {
            let src = containr::mp4::Demuxer::open(&mut file)?;
            let n = choose(src.tracks())?;
            track_count = Some(src.tracks().len());
            let t = &src.tracks()[n];
            let edits = &t.edit_list;
            match edits.entries.as_slice() {
                [] => {}
                [edit]
                    if edit.media_rate == 65536
                        && edit.media_time >= 0
                        && edits.movie_timescale > 0
                        && t.timebase.num == 1 =>
                {
                    start = edit.media_time as u64;
                    media_rate = Some(t.timebase.den);
                    let length = edit
                        .segment_duration
                        .checked_mul(u64::from(t.timebase.den))
                        .ok_or("edit overflow")?
                        / u64::from(edits.movie_timescale);
                    stop = Some(start.checked_add(length).ok_or("edit overflow")?);
                }
                _ => return Err("unsupported MP4 edit timeline".into()),
            }
            n
        }
    } else {
        match track {
            Track::Absolute(n) => n,
            Track::Audio(0) => 0,
            _ => return Err("ambiguous track".into()),
        }
    };
    file.rewind()?;
    let mut count = 0u64;
    let mut pcm = Vec::new();
    if let Some(ordinal) = stereo_ordinal {
        if let Sink::Original {
            rate,
            channels,
            put,
        } = sink
        {
            return packet_original(file, index, rate, channels, limit, put, cancel);
        }
        let mut source = crate::audio::Stereo::open(file, ordinal, 0.)?;
        let rate = source.sample_rate();
        if !(8000..=192000).contains(&rate) {
            return Err("unsupported audio rate".into());
        }
        loop {
            if cancel() {
                return Err("cancelled".into());
            }
            let Some(block) = source.next()? else { break };
            let (pairs, partial) = block.as_chunks::<2>();
            if !partial.is_empty() {
                return Err("truncated stereo frame".into());
            }
            for [left, right] in pairs {
                let mono = (f64::from(*left) + f64::from(*right)) / 65536.;
                if sink.resample(mono, rate, &mut count, limit)? {
                    return Ok(limit);
                }
            }
        }
        if count == 0 {
            return Err("empty audio".into());
        }
        return Ok(count);
    }
    let stream = MediaSourceStream::new(Box::new(file), Default::default());
    let mut hint = Hint::new();
    if !ext.is_empty() {
        hint.with_extension(&ext);
    }
    let mut reader = symphonia::default::get_probe()
        .format(
            &hint,
            stream,
            &FormatOptions::default(),
            &Default::default(),
        )?
        .format;
    let list = reader.tracks();
    if list.len() > 64 {
        return Err("too many tracks".into());
    }
    let selected = list.get(index).ok_or("missing audio stream")?;
    if track_count.is_some_and(|n| n != list.len())
        || container_id.is_some_and(|id| id != selected.id)
        || (track_count.is_none() && list.len() != 1)
    {
        return Err("ambiguous track order".into());
    }
    let params = &selected.codec_params;
    if params.codec == CODEC_TYPE_NULL {
        return Err("unsupported audio codec".into());
    }
    let id = selected.id;
    let mut decoder = symphonia::default::get_codecs().make(params, &DecoderOptions::default())?;
    let mut previous = None;
    let mut end = 0;
    let expected = params.n_frames;
    let timebase = params.time_base;
    let mut decoded = 0u64;
    let mut packets = 0;
    loop {
        if cancel() {
            return Err("cancelled".into());
        }
        let packet = match reader.next_packet() {
            Ok(p) => p,
            Err(Error::IoError(e)) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        };
        packets += 1;
        if packets > 4_000_000 || packet.data.len() > 32 * 1024 * 1024 {
            return Err("packet limit".into());
        }
        if packet.track_id() != id {
            continue;
        }
        if !mkv && packet.ts() != end {
            return Err("discontinuous audio timeline".into());
        }
        end = packet
            .ts()
            .checked_add(packet.dur())
            .ok_or("timestamp overflow")?;
        let audio = decoder.decode(&packet)?;
        let spec = *audio.spec();
        if media_rate.is_some_and(|rate| rate != spec.rate) {
            return Err("unsupported MP4 timescale".into());
        }
        if mkv {
            let tb = timebase.ok_or("missing Matroska clock")?;
            // Compare each absolute timestamp to the exact sample position.
            // The original two-millisecond tolerance accommodates coarse clocks.
            let rate = u128::from(spec.rate);
            let ticks = u128::from(packet.ts()) * u128::from(tb.numer) * rate;
            let samples = u128::from(decoded) * u128::from(tb.denom);
            if tb.numer == 0
                || tb.denom == 0
                || ticks.abs_diff(samples) > rate * u128::from(tb.denom) / 500
            {
                return Err("discontinuous Matroska audio".into());
            }
        }
        let channels = spec.channels.count();
        if !(1..=8).contains(&channels)
            || !(8000..=192000).contains(&spec.rate)
            || audio.capacity() > 1_048_576
            || previous.replace(spec).is_some_and(|old| old != spec)
        {
            return Err("unsupported audio parameters".into());
        }
        if let Sink::Original {
            rate,
            channels: expected_channels,
            put,
        } = &mut sink
        {
            if *rate != spec.rate || *expected_channels as usize != channels {
                return Err("audio format mismatch".into());
            }
            let mut samples = SampleBuffer::<i32>::new(audio.capacity() as u64, spec);
            samples.copy_interleaved_ref(audio);
            pcm.clear();
            for frame in samples.samples().chunks_exact(channels) {
                decoded += 1;
                if decoded <= start || stop.is_some_and(|last| decoded > last) {
                    continue;
                }
                count = count
                    .checked_add(4 * channels as u64)
                    .filter(|n| *n <= limit)
                    .ok_or("audio byte limit")?;
                for sample in frame {
                    pcm.extend_from_slice(&sample.to_le_bytes());
                }
            }
            put(&pcm);
            continue;
        }
        let mut samples = SampleBuffer::<f32>::new(audio.capacity() as u64, spec);
        samples.copy_interleaved_ref(audio);
        for frame in samples.samples().chunks_exact(channels) {
            decoded += 1;
            if decoded <= start || stop.is_some_and(|last| decoded > last) {
                continue;
            }
            let value = frame.iter().map(|v| f64::from(*v)).sum::<f64>() / channels as f64;
            if sink.resample(value, spec.rate, &mut count, limit)? {
                return Ok(limit);
            }
        }
    }
    if count == 0
        || (!mkv && expected.is_some_and(|n| end < n))
        || stop.is_some_and(|last| decoded < last)
    {
        return Err("empty or incomplete audio".into());
    }
    Ok(count)
}

/// Decode at most the opening 390 seconds once for local speech verification.
/// Every classifier window must still be checked against the actual sample count.
pub fn speech_prefix(path: &Path, seconds: u32, cancel: impl Fn() -> bool) -> Result<Vec<i16>> {
    if !(1..=390).contains(&seconds) {
        return Err("invalid speech prefix length".into());
    }
    let limit = seconds as usize * 16_000;
    let mut data = Vec::with_capacity(limit);
    mono(
        path,
        Track::Audio(0),
        16_000,
        limit as u64,
        |v| {
            data.push(v);
            Ok(())
        },
        cancel,
    )?;
    Ok(data)
}

fn speech_spec() -> hound::WavSpec {
    hound::WavSpec {
        channels: 1,
        sample_rate: 16000,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    }
}

/// Encode one complete classifier window without creating an audio file.
pub fn speech_window_wav(samples: &[i16]) -> Result<Vec<u8>> {
    if samples.len() != 30 * 16_000 {
        return Err("incomplete speech window".into());
    }
    let mut wav = io::Cursor::new(Vec::with_capacity(44 + 2 * samples.len()));
    let mut writer = hound::WavWriter::new(&mut wav, speech_spec())?;
    for &v in samples {
        writer.write_sample(v)?;
    }
    writer.finalize()?;
    Ok(wav.into_inner())
}

/// Produce Whisper's mono PCM input in a private staging file.
pub fn speech_wav(
    path: &Path,
    track: usize,
    output: &mut File,
    cancel: impl Fn() -> bool,
) -> Result<u64> {
    let mut writer = hound::WavWriter::new(io::BufWriter::new(output), speech_spec())?;
    const MAX: u64 = 511 * 1024 * 1024 / 2 - 22;
    let samples = mono(
        path,
        Track::Audio(track),
        16000,
        MAX,
        |s| Ok(writer.write_sample(s)?),
        cancel,
    )?;
    if samples >= MAX {
        return Err("speech file too long".into());
    }
    writer.finalize()?;
    Ok(samples)
}

/// 50 ms speech-band energy windows. Retain no decoded audio after scoring.
pub fn energies(
    path: &Path,
    index: u32,
    seconds: u64,
    cancel: impl Fn() -> bool,
) -> Result<Vec<u32>> {
    if !(1..=86400).contains(&seconds) {
        return Err("invalid sync duration".into());
    }
    let mut result = Vec::new();
    let (mut last, mut high, mut low, mut energy, mut n) = (0., 0., 0., 0., 0);
    mono(
        path,
        Track::Absolute(index as usize),
        8000,
        seconds * 8000,
        |sample| {
            let v = f64::from(sample);
            high = 0.927 * (high + v - last);
            last = v;
            low += 0.728 * (high - low);
            energy += low * low;
            n += 1;
            if n == 400 {
                result.push((energy / 400.) as u32);
                energy = 0.;
                n = 0
            }
            Ok(())
        },
        cancel,
    )?;
    Ok(result)
}

/// Decode the sole AVC track in display order and write lossless, all-intra
/// Annex B for offline frame analysis. This elementary stream has no audio.
pub fn intra_avc(input: &Path, output: &mut File) -> Result<u64> {
    use less_avc::{
        ycbcr_image::{DataPlane, Planes, YCbCrImage},
        BitDepth, H264Writer,
    };
    use rust_h264::{
        decoder::OrderedDecoder,
        nal::{parse_avcc, parse_avcc_config, parse_sps_info, NalUnitType},
    };
    let mut src =
        containr::mp4::Demuxer::open(super::regular_file_nofollow(input)?.ok_or("invalid input")?)?;
    let mut video = src
        .tracks()
        .iter()
        .filter(|t| t.kind == containr::TrackKind::Video);
    let t = video.next().cloned().ok_or("missing video")?;
    if video.next().is_some()
        || t.sample_entries.len() != 1
        || !(1..=1_000_000).contains(&t.sample_count)
    {
        return Err("expected a single video track".into());
    }
    let Some(containr::CodecConfig::Avc(bytes)) = &t.sample_entries[0].codec_config else {
        return Err("expected AVC video".into());
    };
    let config = parse_avcc_config(bytes)?;
    if config.sps_nals.len() != 1 || config.pps_nals.is_empty() {
        return Err("invalid parameter sets".into());
    }
    let sps = parse_sps_info(&config.sps_nals[0]).map_err(|_| "bad AVC sequence")?;
    let (w, h) = (sps.width as usize, sps.height as usize);
    if !sps.progressive
        || sps.chroma_format != 1
        || sps.bit_depth_luma != 8
        || sps.bit_depth_chroma != 8
        || sps.coded_width > 4096
        || sps.coded_height > 2304
        || sps.reference_frames > 16
        || w % 2 != 0
        || h % 2 != 0
        || w == 0
        || h == 0
    {
        return Err("expected progressive 8-bit AVC 4:2:0 up to 4096x2304".into());
    }
    let mut decoder = OrderedDecoder::new();
    let mut writer = H264Writer::new(io::BufWriter::new(output))?;
    let mut count = 0;
    let mut emit = |frame: rust_h264::decoder::Frame| -> Result<()> {
        if frame.width != sps.width
            || frame.height != sps.height
            || frame.y.len() != w * h
            || frame.u.len() != w * h / 4
            || frame.v.len() != w * h / 4
        {
            return Err("video dimensions changed".into());
        }
        let stride = w.next_multiple_of(16);
        let pad = |data: &[u8], div: usize| {
            let mut plane = vec![0; stride * h.next_multiple_of(16) / (div * div)];
            for (dst, row) in plane
                .chunks_exact_mut(stride / div)
                .zip(data.chunks_exact(w / div))
            {
                dst[..row.len()].copy_from_slice(row)
            }
            plane
        };
        let y = pad(&frame.y, 1);
        let u = pad(&frame.u, 2);
        let v = pad(&frame.v, 2);
        fn plane(data: &[u8], stride: usize) -> DataPlane<'_> {
            DataPlane {
                data,
                stride,
                bit_depth: BitDepth::Depth8,
            }
        }
        writer.write(&YCbCrImage {
            width: sps.width,
            height: sps.height,
            planes: Planes::YCbCr((
                plane(&y, stride),
                plane(&u, stride / 2),
                plane(&v, stride / 2),
            )),
        })?;
        count += 1;
        Ok(())
    };
    for nal in config.sps_nals.iter().chain(&config.pps_nals) {
        decoder.decode_nal(nal).map_err(|_| "invalid AVC header")?;
    }
    for packet in src.track_packets(t.id)? {
        let p = packet?;
        if p.size > 16 * 1024 * 1024 {
            return Err("oversized AVC packet".into());
        }
        let data = src.read_packet(&p)?;
        let mut rest = data.as_slice();
        let mut units = 0;
        while !rest.is_empty() {
            let prefix = rest.get(..config.length_size).ok_or("short NAL prefix")?;
            let len = prefix.iter().fold(0usize, |n, &b| (n << 8) | b as usize);
            units += 1;
            if len == 0 || units > 4096 {
                return Err("invalid NAL count or length".into());
            }
            rest = rest
                .get(config.length_size + len..)
                .ok_or("truncated NAL")?;
        }
        let nals = parse_avcc(&data, config.length_size);
        if nals.len() != units {
            return Err("invalid AVC sample".into());
        }
        for nal in nals {
            if nal.nal_unit_type == NalUnitType::Sps {
                return Err("in-band sequence changes unsupported".into());
            }
            for frame in decoder.decode_nal(&nal).map_err(|_| "AVC decode failed")? {
                emit(frame)?
            }
        }
    }
    for frame in decoder.flush() {
        emit(frame)?
    }
    writer.into_inner().flush()?;
    if count != t.sample_count {
        return Err("incomplete AVC output".into());
    }
    Ok(count)
}

/// Convert an ASS/SSA dialogue payload to readable text. Positioning, colour
/// and animation overrides have no equivalent in an SRT cue. Suppress vector
/// drawing coordinates until the next \p0 or style reset.
pub fn ass_dialogue_text(raw: &str) -> String {
    let mut chars = raw.chars().peekable();
    let mut text = String::new();
    let mut drawing = false;
    while let Some(c) = chars.next() {
        match c {
            '{' => {
                let tags: String = chars.by_ref().take_while(|&ch| ch != '}').collect();
                for tag in tags.split('\\').skip(1) {
                    if let Some(size) = tag
                        .strip_prefix('p')
                        .and_then(|v| v.trim().parse::<i32>().ok())
                    {
                        drawing = size > 0;
                    } else if tag.starts_with('r') {
                        drawing = false;
                    }
                }
            }
            _ if drawing => {}
            '\\' => match chars.peek() {
                Some('N' | 'n') => {
                    chars.next();
                    text.push('\n');
                }
                Some('h') => {
                    chars.next();
                    text.push('\u{a0}');
                }
                Some('{' | '}' | '\\') => text.push(chars.next().unwrap_or_default()),
                _ => text.push(c),
            },
            _ => text.push(c),
        }
    }
    text
}

/// Recover timed text using the same edit-list and timebase mapping as packet
/// copy. Reject bitmap and unrecognized payloads.
pub fn subtitle_srt(path: &Path, index: u32, limit: usize) -> Result<Vec<u8>> {
    let file = super::regular_file_nofollow(path)?.ok_or("invalid input")?;
    subtitle_srt_from_file(file, index, limit)
}

// tx3g samples begin with a byte-counted string. Optional styling boxes
// follow the string. They contain binary data and must never become cue text.
fn plain_tx3g(mut data: Vec<u8>) -> Result<Vec<u8>> {
    let length = usize::from(u16::from_be_bytes(
        data.get(..2).ok_or("missing text length")?.try_into()?,
    ));
    let mut boxes = data.get(2 + length..).ok_or("short text sample")?;
    while !boxes.is_empty() {
        let header = boxes.get(..8).ok_or("short text modifier")?;
        let size = u32::from_be_bytes(header[..4].try_into()?) as usize;
        if size < 8
            || !matches!(
                &header[4..8],
                b"styl"
                    | b"hlit"
                    | b"hclr"
                    | b"krok"
                    | b"dlay"
                    | b"href"
                    | b"tbox"
                    | b"blnk"
                    | b"twrp"
            )
        {
            return Err("unsupported text modifier".into());
        }
        boxes = boxes.get(size..).ok_or("short text modifier")?;
    }
    data.truncate(2 + length);
    if let Some(bom @ (b"\xfe\xff" | b"\xff\xfe")) = data.get(2..4) {
        if length % 2 != 0 {
            return Err("invalid UTF-16 cue".into());
        }
        let units: Vec<_> = data[4..]
            .as_chunks::<2>()
            .0
            .iter()
            .map(|&pair| {
                if bom == b"\xfe\xff" {
                    u16::from_be_bytes(pair)
                } else {
                    u16::from_le_bytes(pair)
                }
            })
            .collect();
        let text = String::from_utf16(&units)?;
        data.clear();
        data.extend_from_slice(&u16::try_from(text.len())?.to_be_bytes());
        data.extend_from_slice(text.as_bytes());
    }
    Ok(data)
}

/// Read from the same authorized descriptor used for playback, without
/// reopening a path that may have changed since the access check.
pub fn subtitle_srt_from_file(mut file: File, index: u32, limit: usize) -> Result<Vec<u8>> {
    use containr::{mkv, mp4, TrackKind};
    use std::io::Read;
    fn stamp(t: i64) -> String {
        format!(
            "{:02}:{:02}:{:02},{:03}",
            t / 3600000,
            t / 60000 % 60,
            t / 1000 % 60,
            t % 1000
        )
    }
    if !file.metadata()?.is_file() {
        return Err("invalid input".into());
    }
    file.rewind()?;
    let mut magic = [0; 8];
    file.read_exact(&mut magic)?;
    file.rewind()?;
    macro_rules! extract {
        ($source:expr) => {{
            let mut source = $source;
            let t = source.tracks().get(index as usize).ok_or("missing track")?;
            let tx3g = t.codec().is_some_and(|c| &c.0 == b"tx3g");
            if t.kind != TrackKind::Subtitle
                || t.sample_count > 100_000
                || t.matroska
                    .as_ref()
                    .is_some_and(|m| !m.content_encodings.is_empty())
            {
                return Err("expected a bounded subtitle track".into());
            }
            let packets = source
                .track_packets(t.id)?
                .take(100_001)
                .collect::<std::result::Result<Vec<_>, _>>()?;
            if packets.len() > 100_000 {
                return Err("too many cues".into());
            }
            let plan = if t.matroska.is_some() {
                mkv::StreamCopy::plan(t, &packets)?
            } else {
                mkv::StreamCopy::plan_rounded(t, &packets, 1_000_000)?
            };
            let tb = plan.spec.timebase;
            if tb.den == 0 || tb.num == 0 {
                return Err("invalid subtitle timebase".into());
            }
            let millis = |ticks: i64| {
                i64::try_from(
                    (i128::from(ticks) * i128::from(tb.num) * 1000 + i128::from(tb.den) / 2)
                        / i128::from(tb.den),
                )
            };
            let ass = match plan.spec.matroska.codec_id.as_str() {
                "S_TEXT/UTF8" | "S_TEXT/WEBVTT" => false,
                "S_TEXT/ASS" | "S_TEXT/SSA" => true,
                _ => return Err("unsupported text codec".into()),
            };
            let mut out = Vec::new();
            let mut number = 0;
            let mut input_bytes = 0usize;
            for packet in packets {
                input_bytes = input_bytes.saturating_add(packet.size as usize);
                if packet.size > 65537 || input_bytes > limit.saturating_mul(2) {
                    return Err("oversized text sample".into());
                }
                let data = source.read_packet(&packet)?;
                let data = if tx3g { plain_tx3g(data)? } else { data };
                let Some(cue) = plan.packet(&packet, &data)? else {
                    continue;
                };
                let text = std::str::from_utf8(cue.data)?;
                let plain;
                let text = if ass {
                    // Matroska stores ReadOrder, Layer, Style, Name, MarginL,
                    // MarginR, MarginV, Effect, Text. Text may contain commas.
                    plain = ass_dialogue_text(text.splitn(9, ',').nth(8).ok_or("bad ASS cue")?);
                    plain.trim()
                } else {
                    text
                };
                if text.is_empty() {
                    continue;
                }
                let start = cue.pts;
                let end = start
                    .checked_add(i64::try_from(cue.duration.ok_or("missing cue duration")?)?)
                    .ok_or("timestamp overflow")?;
                let start = millis(start)?;
                let end = millis(end)?;
                if cue.pts < 0 || end <= start || end >= 360000000 || text.contains('\0') {
                    return Err("invalid subtitle cue".into());
                }
                number += 1;
                writeln!(
                    &mut out,
                    "{number}\n{} --> {}\n{text}\n",
                    stamp(start),
                    stamp(end)
                )?;
                if out.len() > limit {
                    return Err("subtitle byte limit exceeded".into());
                }
            }
            if number == 0 {
                return Err("no text cues".into());
            }
            Ok(out)
        }};
    }
    let reader = io::BufReader::new(file);
    if &magic[..4] == b"\x1aE\xdf\xa3" {
        let src = mkv::Demuxer::open(reader)?;
        if src.truncated() {
            return Err("incomplete subtitle container".into());
        }
        extract!(src)
    } else if matches!(&magic[4..], b"ftyp" | b"wide" | b"free" | b"moov" | b"mdat") {
        extract!(mp4::Demuxer::open(reader)?)
    } else {
        Err("unsupported subtitle container".into())
    }
}

/// Make a fresh staged copy whose only edit is the audio language. Returns
/// false without creating an output if the file requires a full remux.
/// The caller owns the staging path and must discard it on any error.
pub fn copy_with_audio_language(
    path: &std::path::Path,
    output: &std::path::Path,
    language: [u8; 3],
    cancel: impl Fn() -> bool,
) -> std::io::Result<bool> {
    use std::io::{Error, ErrorKind, SeekFrom};
    if !language.iter().all(u8::is_ascii_lowercase) {
        return Err(Error::new(ErrorKind::InvalidInput, "invalid language"));
    }
    let mut file = super::regular_file_nofollow(path)?
        .ok_or_else(|| Error::new(ErrorKind::InvalidInput, "invalid media input"))?;
    let len = file.metadata()?.len();
    if len < 4 {
        return Ok(false);
    }
    let mut magic = [0; 4];
    file.read_exact(&mut magic)?;
    let (at, patch) = if magic == *b"\x1aE\xdf\xa3" {
        let Some(edit) = super::matroska::audio_language_patch(&mut file, len, language) else {
            return Ok(false);
        };
        edit
    } else {
        let Some(offset) = super::mp4::audio_language_offset(&mut file, len) else {
            return Ok(false);
        };
        let code = language
            .into_iter()
            .fold(0u16, |code, c| (code << 5) | u16::from(c - 96));
        (offset, code.to_be_bytes().to_vec())
    };
    file.rewind()?;
    let mut target = File::create_new(output)?;
    let mut block = vec![0; 1024 * 1024];
    let mut remaining = len;
    while remaining > 0 {
        if cancel() {
            return Err(Error::new(ErrorKind::Interrupted, "cancelled"));
        }
        let n = remaining.min(block.len() as u64) as usize;
        file.read_exact(&mut block[..n])?;
        target.write_all(&block[..n])?;
        remaining -= n as u64;
    }
    target.seek(SeekFrom::Start(at))?;
    target.write_all(&patch)?;
    target.sync_all()?;
    Ok(true)
}

mod speech_models;
pub use speech_models::*;

/// Serialize model loads across captions and YouTube language checks. Both
/// callers recheck headroom while holding this guard before spawning a worker.
pub static SPEECH_WORKER: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());
