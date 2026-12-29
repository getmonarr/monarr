//! Packet-copy publishing for feed and conversion jobs. Inputs and outputs live in private staging.
use containr::{mkv, mp4, Language, TrackKind};
use std::{
    collections::HashMap,
    fs::{File, OpenOptions},
    io,
    path::Path,
};

type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;
pub struct Captions {
    pub language: [u8; 3],
    pub webvtt: String,
}

// An MP4 sample table can shorten the last AAC access unit to the movie
// boundary. The compressed AAC-LC frame still yields 1024 samples in MKV.
// Plan with that full span and one exact edit so the muxer writes the trim
// as DiscardPadding, including when there was no MP4 edit. This changes
// neither the packet bytes nor the starting timestamps.
fn clipped_aac(track: &containr::Track, packets: &[containr::Packet]) -> Option<containr::Track> {
    let (last, before) = packets.split_last()?;
    let tail = last.duration?;
    if track.kind != TrackKind::Audio
        || track.matroska.is_some()
        || track.sample_entries.len() != 1
        || !(1..1024).contains(&tail)
        || track.timebase.num != 1
        || packets.len() > 4_000_000
    {
        return None;
    }
    let entry = track.sample_entry()?;
    if entry.fourcc.0 != *b"mp4a" {
        return None;
    }
    let (rate, _) = crate::mp4::aac(entry.raw.get(8..)?, true)?;
    if track.timebase.den != rate
        || packets.iter().enumerate().any(|(i, p)| {
            p.pts != i as i64 * 1024 || p.dts != Some(p.pts) || p.description_index != 1
        })
        || before.iter().any(|p| p.duration != Some(1024))
    {
        return None;
    }
    let microseconds = |n: u64, scale: u32| -> Option<u64> {
        let scale = u128::from(scale);
        let value = u128::from(n) * u128::from(crate::clock::MICROSECONDS);
        u64::try_from((value + scale / 2).checked_div(scale)?).ok()
    };
    let (start, end) = match track.edit_list.entries.as_slice() {
        [] => (0, u64::MAX),
        [media]
            if media.media_rate == containr::EditEntry::NORMAL_RATE && media.media_time >= 0 =>
        {
            let duration = if media.segment_duration == 0 {
                u64::MAX
            } else {
                microseconds(media.segment_duration, track.edit_list.movie_timescale)?
            };
            (media.media_time, duration)
        }
        _ => return None,
    };
    let samples = u64::try_from(last.pts.checked_add(tail as i64)?.checked_sub(start)?).ok()?;
    let duration = microseconds(samples, rate)?.min(end);
    if duration == 0 {
        return None;
    }
    let mut adjusted = track.clone();
    adjusted.edit_list = containr::EditList {
        movie_timescale: crate::clock::MICROSECONDS,
        entries: vec![containr::EditEntry {
            segment_duration: duration,
            media_time: start,
            media_rate: containr::EditEntry::NORMAL_RATE,
        }],
    };
    Some(adjusted)
}

pub(crate) fn matroska_plan(
    track: &containr::Track,
    packets: &mut [containr::Packet],
    scale: u64,
) -> containr::Result<mkv::StreamCopy> {
    if let Some(adjusted) = clipped_aac(track, packets) {
        if let Some(last) = packets.last_mut() {
            last.duration = Some(1024);
        }
        return mkv::StreamCopy::plan_rounded(&adjusted, packets, scale);
    }
    mkv::StreamCopy::plan_rounded(track, packets, scale)
}

fn millis(raw: &str) -> Option<i64> {
    let (clock, ms) = raw.split_once('.')?;
    let mut parts = clock.rsplit(':');
    let sec: i64 = parts.next()?.parse().ok()?;
    let min: i64 = parts.next()?.parse().ok()?;
    let hours: i64 = parts.next().unwrap_or("0").parse().ok()?;
    if parts.next().is_some()
        || !(0..60).contains(&sec)
        || !(0..60).contains(&min)
        || !(0..=999).contains(&hours)
        || ms.len() != 3
        || !ms.bytes().all(|c| c.is_ascii_digit())
    {
        return None;
    }
    Some(((hours * 60 + min) * 60 + sec) * 1000 + ms.parse::<i64>().ok()?)
}

fn cues(vtt: &str) -> Result<Vec<(i64, i64, String)>> {
    let invalid = || {
        io::Error::new(
            io::ErrorKind::InvalidData,
            "invalid or overlapping WebVTT cues",
        )
    };
    let text = vtt.trim_start_matches('\u{feff}').replace("\r\n", "\n");
    if !text.starts_with("WEBVTT") || text.len() > 4 * 1024 * 1024 {
        return Err(invalid().into());
    }
    let mut out = Vec::new();
    let mut last = 0;
    for block in text.split("\n\n").skip(1) {
        let mut lines = block.trim().lines();
        let Some(first) = lines.next() else { continue };
        if first.starts_with("NOTE") || matches!(first, "STYLE" | "REGION") {
            continue;
        }
        let timing = if first.contains("-->") {
            first
        } else {
            lines.next().ok_or_else(invalid)?
        };
        let (a, b) = timing.split_once("-->").ok_or_else(invalid)?;
        let start = millis(a.trim()).ok_or_else(invalid)?;
        let end = millis(b.split_whitespace().next().ok_or_else(invalid)?).ok_or_else(invalid)?;
        if start < last || start >= end || out.len() >= 100_000 {
            return Err(invalid().into());
        }
        let mut tag = false;
        let plain = lines
            .collect::<Vec<_>>()
            .join("\n")
            .chars()
            .filter(|c| match c {
                '<' => {
                    tag = true;
                    false
                }
                '>' => {
                    tag = false;
                    false
                }
                _ => !tag,
            })
            .collect::<String>()
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&amp;", "&");
        if plain.trim().is_empty() || plain.len() > 65535 || tag {
            return Err(invalid().into());
        }
        out.push((start, end, plain));
        last = end;
    }
    if out.is_empty() {
        return Err(invalid().into());
    }
    Ok(out)
}

fn create(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .read(true)
        .write(true)
        .create_new(true)
        .open(path)
}

/// Copy an MP4 into a new MP4 with timed text, or into Matroska. The caller
/// retains the source until this function and subsequent inspection succeed.
pub fn copy_video(
    input: &Path,
    output: &Path,
    subtitles: &[Captions],
    matroska: bool,
) -> Result<()> {
    copy_video_inner(input, output, subtitles, matroska, false, || false)
}

/// A library conversion must preserve metadata or fall back to the existing muxer.
pub fn remux_library_mkv(input: &Path, output: &Path, cancelled: impl Fn() -> bool) -> Result<()> {
    copy_video_inner(input, output, &[], true, true, cancelled)
}

fn copy_video_inner(
    input: &Path,
    output: &Path,
    subtitles: &[Captions],
    matroska: bool,
    preserve_tags: bool,
    cancelled: impl Fn() -> bool,
) -> Result<()> {
    if cancelled() {
        return Err("packet copy cancelled".into());
    }
    if matroska && !subtitles.is_empty() {
        return Err("embed subtitles before Matroska conversion".into());
    }
    let mut source = mp4::Demuxer::open(io::BufReader::new(
        super::regular_file_nofollow(input)?.ok_or("invalid packet copy input")?,
    ))?;
    if source.tracks().len() + subtitles.len() > 64
        || !source.tracks().iter().any(|t| t.kind == TrackKind::Video)
    {
        return Err("missing video or excessive track count".into());
    }
    let mut file = create(output)?;
    let mut written = 0;
    let mut remaining = 4_000_000usize;
    macro_rules! copy {
        ($writer:ident, $plan:expr, $packet:expr) => {{
            let mut plans = HashMap::new();
            for t in source.tracks().iter().filter(|t| !t.chapter_track) {
                if cancelled() {
                    return Err("packet copy cancelled".into());
                }
                let mut packets = source
                    .track_packets(t.id)?
                    .take(remaining + 1)
                    .collect::<std::result::Result<Vec<_>, _>>()?;
                remaining = remaining
                    .checked_sub(packets.len())
                    .ok_or("too many packets")?;
                if packets.is_empty() {
                    return Err("empty source track".into());
                }
                let plan = ($plan)(t, &mut packets)?;
                let id = $writer.add_track(plan.spec.clone())?;
                plans.insert(t.id, (id, plan));
            }
            for packet in source.packets() {
                if cancelled() {
                    return Err("packet copy cancelled".into());
                }
                let packet = packet?;
                if let Some((id, plan)) = plans.get(&packet.track_id) {
                    if packet.size > 64 * 1024 * 1024 {
                        return Err("oversized media packet".into());
                    }
                    let data = source.read_packet(&packet)?;
                    if let Some(block) = ($packet)(plan.packet(&packet, &data)?) {
                        $writer.write_packet(*id, &block)?;
                        written += 1;
                    }
                }
            }
        }};
    }
    if matroska {
        let mut mux = mkv::Muxer::new(
            &mut file,
            mkv::MkvOptions {
                timestamp_scale: crate::clock::MKV_TICK_NS,
                ..Default::default()
            },
        )?;
        if preserve_tags {
            mux.set_metadata(mkv::tags_from_mp4(source.metadata())?)?;
        }
        mux.set_chapters(source.chapters().to_vec())?;
        copy!(
            mux,
            |t, p: &mut [containr::Packet]| matroska_plan(t, p, crate::clock::MKV_TICK_NS),
            std::convert::identity
        );
        mux.finish()?;
    } else {
        let options = mp4::MuxOptions {
            faststart: true,
            movie_timescale: crate::clock::MICROSECONDS,
            ..Default::default()
        };
        let scale = options.movie_timescale;
        let mut mux = mp4::Muxer::new(&mut file, options)?;
        mux.set_chapters(mp4::StreamCopy::chapters(source.chapters()))?;
        mux.set_metadata(source.metadata().to_vec())?;
        let mut tracks = Vec::new();
        for sub in subtitles {
            let mut spec =
                mp4::TrackSpec::new(TrackKind::Subtitle, 1000, mp4::SampleEntrySpec::Tx3g);
            spec.language = Language::Iso639(sub.language);
            spec.packet_format = mp4::PacketFormat::PlainText;
            tracks.push((mux.add_track(spec)?, cues(&sub.webvtt)?));
        }
        copy!(
            mux,
            |t, p: &[containr::Packet]| mp4::StreamCopy::plan(t, p, scale),
            Some
        );
        for (id, cues) in tracks {
            for (start, end, text) in cues {
                mux.write_packet(
                    id,
                    &mp4::PacketIn {
                        data: text.as_bytes(),
                        pts: start,
                        dts: start,
                        duration: Some((end - start) as u64),
                        sync: true,
                    },
                )?;
            }
        }
        mux.finish()?;
    }
    if written == 0 {
        return Err("empty media output".into());
    }
    file.sync_all()?;
    Ok(())
}
