//! Full stream verification. Metadata alone never proves that media decodes.
use anyhow::{ensure, Context, Result};
use containr::TrackKind;
use serde_json::{json, Value};
use std::{
    fs::File,
    io::{self, Read, Seek},
};

use crate::{audio::AudioDecoder, input::Input, video};

#[derive(Default, Debug)]
struct Counts {
    video: usize,
    audio: usize,
    frames: u64,
    samples: u64,
    duration: f64,
}

impl Counts {
    fn report(self) -> Result<Value> {
        ensure!(
            self.video + self.audio > 0 && self.duration.is_finite() && self.duration > 0.,
            "empty or untimed media"
        );
        let duration_us = (self.duration * f64::from(crate::clock::MICROSECONDS)).round() as u64;
        Ok(json!({
            "decoder":"rust",
            "video_tracks":self.video, "audio_tracks":self.audio,
            "video_frames":self.frames, "audio_samples":self.samples,
            "duration_us":duration_us,
            "duration":duration_us as f64 / f64::from(crate::clock::MICROSECONDS),
        }))
    }
}

/// Decode all timed audio and video, without trusting an extension or
/// reopening the source path. The caller owns cancellation and wall time.
pub fn verify(mut file: File, cancel: impl Fn() -> bool) -> Result<Value> {
    let before = file.metadata()?;
    ensure!(
        before.is_file() && before.len() > 0,
        "invalid verification input"
    );
    let witness = file.try_clone()?;
    let mut header = [0; 12];
    file.rewind()?;
    file.read_exact(&mut header)?;
    file.rewind()?;
    let stats = if header[..4] == [0x1a, 0x45, 0xdf, 0xa3]
        || matches!(
            &header[4..8],
            b"ftyp" | b"wide" | b"moov" | b"mdat" | b"free"
        ) {
        verify_container(Input::open(file)?, &cancel)?
    } else {
        verify_audio(file, &cancel)?
    };
    let after = witness.metadata()?;
    ensure!(
        before.len() == after.len() && before.modified()? == after.modified()?,
        "media changed during decode"
    );
    stats.report()
}

fn verify_container(mut input: Input, cancel: &impl Fn() -> bool) -> Result<Counts> {
    let mut stats = Counts::default();
    let nominal = match &input {
        Input::Mp4(src) => Some(src.movie_duration() as f64 / f64::from(src.movie_timescale())),
        Input::Mkv(src) => src
            .info()
            .duration
            .map(|d| d * src.info().timestamp_scale as f64 / 1e9),
    };
    for track in input.tracks().to_vec() {
        ensure!(!cancel(), "verification cancelled");
        let tick = f64::from(track.timebase.num) / f64::from(track.timebase.den);
        let mut first = i64::MAX;
        let mut last = i64::MIN;
        let mut count = 0u64;
        let mut discard_ns = 0i64;
        let mut audio = match track.kind {
            TrackKind::Video => None,
            TrackKind::Audio => Some(AudioDecoder::new(&track)?),
            _ => continue,
        };
        for p in input.packets(track.id)? {
            let p = p?;
            ensure!(
                p.size > 0 && p.index == count,
                "empty or out-of-order sample"
            );
            count += 1;
            first = first.min(p.pts);
            if let Some(trim) = p.discard_padding {
                ensure!((0..=120_000_000).contains(&trim), "invalid discard padding");
                discard_ns = discard_ns
                    .checked_add(trim)
                    .context("excessive discard padding")?;
            }
            last = last.max(
                p.pts
                    .checked_add(i64::try_from(p.duration.unwrap_or(0))?)
                    .context("timestamp overflow")?,
            );
            if let Some(decoder) = &mut audio {
                ensure!(
                    !cancel() && p.size <= 1024 * 1024,
                    "cancelled or oversized audio packet"
                );
                decoder
                    .send(input.read(&p)?, p.pts)
                    .with_context(|| format!("audio track {}, sample {}", track.id, p.index))?;
                while decoder.receive()?.is_some() {}
            }
        }
        ensure!(count == track.sample_count && count > 0, "incomplete track");
        let span = last.checked_sub(first).context("invalid timeline")? as f64 * tick;
        let decoded_duration = if let Some(mut decoder) = audio {
            decoder.finish()?;
            while decoder.receive()?.is_some() {}
            ensure!(
                decoder.frames > 0 && decoder.samples > 0,
                "empty audio output"
            );
            let seconds = decoder.samples as f64 / f64::from(decoder.rate);
            // Packet padding and rounded Matroska block timestamps can move
            // the track edge, but cannot explain missing runs of samples.
            ensure!(
                (seconds - span).abs() <= 0.25,
                "decoded audio duration differs from packet timeline"
            );
            stats.audio += 1;
            stats.samples += decoder.samples;
            seconds
        } else {
            stats.frames += video::decode(&mut input, &track, cancel, |_| Ok(()))?;
            stats.video += 1;
            span
        };
        // Keep the decoded count (including priming) as integrity evidence.
        // Report the duration a viewer would hear or see after timeline edits.
        let presentation = if let Some(mkv) = &track.matroska {
            first as f64 * tick + decoded_duration
                - (mkv.codec_delay as f64 + discard_ns as f64) / 1e9
        } else if track.edit_list.entries.is_empty() {
            first as f64 * tick + decoded_duration
        } else {
            let edits = &track.edit_list;
            ensure!(edits.movie_timescale > 0, "missing edit timebase");
            let mut duration = 0u64;
            for edit in &edits.entries {
                ensure!(
                    edit.media_rate == 65536 && edit.media_time >= -1,
                    "unsupported edit"
                );
                duration = duration
                    .checked_add(edit.segment_duration)
                    .context("invalid edit duration")?;
                if edit.media_time >= 0 {
                    let end = edit.media_time as f64 * tick
                        + edit.segment_duration as f64 / f64::from(edits.movie_timescale);
                    ensure!(
                        end <= last as f64 * tick + 0.25,
                        "edit exceeds decoded media"
                    );
                }
            }
            duration as f64 / f64::from(edits.movie_timescale)
        };
        ensure!(
            presentation > 0. && presentation.is_finite(),
            "invalid presentation duration"
        );
        stats.duration = stats.duration.max(presentation);
    }
    if let Some(seconds) = nominal.filter(|v| v.is_finite() && *v >= 1.) {
        ensure!(
            (stats.duration - seconds).abs() <= 0.5,
            "inconsistent decoded timeline"
        );
    }
    Ok(stats)
}

fn verify_audio(file: File, cancel: &impl Fn() -> bool) -> Result<Counts> {
    use symphonia::core::{
        codecs::DecoderOptions, errors::Error, io::MediaSourceStream, probe::Hint,
    };
    let source = MediaSourceStream::new(Box::new(file), Default::default());
    let mut reader = symphonia::default::get_probe()
        .format(
            &Hint::new(),
            source,
            &Default::default(),
            &Default::default(),
        )?
        .format;
    let [track] = reader.tracks() else {
        anyhow::bail!("expected one audio track")
    };
    let id = track.id;
    let params = &track.codec_params;
    let expected = params.n_frames;
    let mut decoder =
        symphonia::default::get_codecs().make(params, &DecoderOptions { verify: true })?;
    let mut count = 0u64;
    let mut samples = 0u64;
    let mut rate = None;
    loop {
        ensure!(!cancel(), "verification cancelled");
        let p = match reader.next_packet() {
            Ok(packet) => packet,
            Err(Error::IoError(e)) if e.kind() == io::ErrorKind::UnexpectedEof => break,
            Err(e) => return Err(e.into()),
        };
        count += 1;
        ensure!(
            p.track_id() == id && count <= 4_000_000 && p.data.len() <= 32 * 1024 * 1024,
            "invalid audio packet"
        );
        let frame = decoder.decode(&p)?;
        let r = frame.spec().rate;
        ensure!(
            r > 0 && *rate.get_or_insert(r) == r,
            "audio sample rate changed"
        );
        samples += frame.frames() as u64;
    }
    let rate = rate.context("missing audio")?;
    ensure!(
        samples > 0 && decoder.finalize().verify_ok != Some(false),
        "failed audio verification"
    );
    if let Some(n) = expected.filter(|n| *n > 0) {
        ensure!(n.abs_diff(samples) <= 2304, "truncated audio track");
    }
    Ok(Counts {
        audio: 1,
        samples,
        duration: samples as f64 / f64::from(rate),
        ..Counts::default()
    })
}
