//! All-channel listening receipts for independently decodable Dolby and DTS
//! frames. Reject timing ambiguity, padding changes and layout changes.
use super::Result;
use crate::{audio::AudioDecoder, clock::rescale, input::Input};

pub(super) fn original_s32(
    mut input: Input,
    index: usize,
    rate: u32,
    channels: u32,
    limit: u64,
    put: &mut dyn FnMut(&[u8]),
    cancel: impl Fn() -> bool,
) -> Result<u64> {
    let track = &input.tracks()[index];
    let mut decoder = AudioDecoder::new(track)?;
    if decoder.rate != rate || !matches!(channels, 1 | 2 | 6) {
        return Err("unsupported surround audio format".into());
    }
    let timebase = track.timebase;
    let mut skip = 0;
    let mut end = None;
    let mut first_clock = None;
    let mut slop = 0;
    if let Some(mkv) = &track.matroska {
        // A Matroska Dolby CodecDelay of one 256-sample block shifts
        // presentation timestamps. It does not discard decoded samples.
        // Match the complete track consumed by the listening reviewer.
        let dolby_delay = matches!(track.codec_id(), Some("A_AC3" | "A_EAC3"))
            && mkv
                .codec_delay
                .abs_diff((256_000_000_000 + u64::from(rate) / 2) / u64::from(rate))
                <= 1;
        if (mkv.codec_delay != 0 && !dolby_delay)
            || mkv
                .audio
                .as_ref()
                .is_none_or(|a| a.channels != u64::from(channels))
        {
            return Err("unexpected surround codec delay or channels".into());
        }
        slop = (u64::from(rate) * u64::from(timebase.num))
            .div_ceil(u64::from(timebase.den))
            .min(u64::from(rate) / 1000 + 1);
    } else {
        if timebase.num != 1 || timebase.den != rate {
            return Err("unexpected surround media clock".into());
        }
        first_clock = Some(0);
        let duration = track.duration.ok_or("missing surround duration")?;
        end = Some(duration);
        let timescale = track.edit_list.movie_timescale;
        match track.edit_list.entries.as_slice() {
            [] => {}
            [edit]
                if edit.media_rate == 65536
                    && timescale > 0
                    && (0..=1536).contains(&edit.media_time) =>
            {
                skip = edit.media_time as u64;
                let length = rescale(
                    i64::try_from(edit.segment_duration)?,
                    containr::Timebase::from_timescale(timescale),
                    rate,
                )?;
                let tick = u64::from(rate)
                    .div_ceil(u64::from(timescale))
                    .min(u64::from(rate) / 1000 + 1);
                if length <= 0 || duration.abs_diff(skip + length as u64) > tick {
                    return Err("ambiguous surround audio edit".into());
                }
            }
            _ => return Err("unsupported surround audio edit".into()),
        }
    }
    let mut samples = 0u64;
    let mut count = 0u64;
    let frame_bytes = channels as usize * 4;
    for packet in input.packets(track.id)? {
        let packet = packet?;
        if cancel()
            || packet.lace.is_some()
            || !matches!(packet.discard_padding, None | Some(0))
            || !(1..=1_048_576).contains(&packet.size)
            || packet.dts.is_some_and(|v| v != packet.pts)
        {
            return Err("unsupported or cancelled surround packet".into());
        }
        let clock = rescale(packet.pts, timebase, rate)?;
        let expected = first_clock
            .get_or_insert(clock)
            .checked_add_unsigned(samples)
            .ok_or("audio clock overflow")?;
        if clock.abs_diff(expected) > slop {
            return Err("discontinuous surround audio".into());
        }
        decoder.send(input.read(&packet)?, clock)?;
        let (pts, pcm) = decoder
            .receive_original_s32(channels)?
            .ok_or("missing decoded surround frame")?;
        let frames = (pcm.len() / frame_bytes) as u64;
        if pts != clock
            || decoder.receive_original_s32(channels)?.is_some()
            || (end.is_some() && packet.duration != Some(frames))
        {
            return Err("ambiguous surround packet clock".into());
        }
        samples += frames;
        let trim = skip.min(frames);
        skip -= trim;
        let audio = &pcm[trim as usize * frame_bytes..];
        count = count
            .checked_add(audio.len() as u64)
            .filter(|n| *n <= limit)
            .ok_or("audio byte limit")?;
        put(audio);
    }
    decoder.finish()?;
    if count == 0
        || skip != 0
        || end.is_some_and(|v| v != samples)
        || decoder.receive_original_s32(channels)?.is_some()
    {
        return Err("incomplete surround audio".into());
    }
    Ok(count)
}
