//! Interleave copied tracks with video as it leaves the encoder. No decoded
//! movie, encoded intermediate or second source open is needed.
use super::{Options, Stamp, CLOCK};
use crate::{
    encode::{Codec, Unit, VideoEncoder},
    input::{Input, Packets},
};
use anyhow::{bail, ensure, Context, Result};
use containr::{mkv, mp4, EditEntry, EditList, Packet, Timebase, Track};
use std::{fs::File, iter::Peekable};

enum Writer<'a> {
    Mp4(Box<mp4::Muxer<&'a mut File>>, Option<mp4::TrackId>),
    Mkv(Box<mkv::Muxer<&'a mut File>>, Option<mkv::TrackId>, u64),
}

enum CopyPlan {
    Mp4(mp4::TrackId, Box<mp4::StreamCopy>),
    Mkv(mkv::TrackId, Box<mkv::StreamCopy>),
}

struct CopyTrack {
    id: u32,
    timebase: Timebase,
    packets: Peekable<Packets>,
    plan: CopyPlan,
}

pub(super) struct Sink<'a> {
    writer: Writer<'a>,
    copy: Vec<CopyTrack>,
    first: u64,
}

fn mp4_video(
    track: &Track,
    enc: &VideoEncoder,
    schedule: &[Stamp],
    scale: u32,
    tone_map: bool,
) -> Result<mp4::TrackSpec> {
    // A replacement picture has its own sample entry. A Matroska source can
    // use a codec that the MP4 packet copier cannot mux unchanged, e.g. VP9.
    let mut spec = if let Some(mat) = &track.matroska {
        let v = mat.video.as_ref().context("missing Matroska video")?;
        let mut spec = mp4::TrackSpec::new(
            containr::TrackKind::Video,
            CLOCK,
            mp4::SampleEntrySpec::Raw(Vec::new()),
        );
        spec.language = track.language;
        spec.enabled = mat.enabled;
        spec.metadata = track.metadata.clone();
        let (w, h) = match (v.display_width, v.display_height, v.display_unit) {
            (Some(w), Some(h), containr::matroska::DisplayUnit::Pixels) => {
                (u16::try_from(w)?, u16::try_from(h)?)
            }
            (Some(w), Some(h), containr::matroska::DisplayUnit::AspectRatio) if h != 0 => {
                let display = u128::from(enc.height) * u128::from(w) / u128::from(h);
                (u16::try_from(display)?, enc.height)
            }
            (None, None, _) => (enc.width, enc.height),
            _ => bail!("unsupported display dimensions"),
        };
        ensure!(w != 0 && h != 0, "zero display dimensions");
        spec.display_width = u32::from(w) << 16;
        spec.display_height = u32::from(h) << 16;
        let x = u32::from(w) * u32::from(enc.height);
        let y = u32::from(h) * u32::from(enc.width);
        if x != y {
            spec.pixel_aspect = Some(containr::PixelAspect {
                h_spacing: x,
                v_spacing: y,
            });
        }
        spec
    } else {
        mp4::TrackSpec::copy_from(track)?
    };
    spec.timescale = CLOCK;
    spec.default_duration = None;
    spec.pixel_aspect = track
        .video()
        .and_then(|v| v.pixel_aspect)
        .or(spec.pixel_aspect);
    spec.colour = if tone_map {
        Some(super::tone::SDR)
    } else {
        track.colour()
    };
    spec.edit_list = EditList::default();
    let visual = match enc.codec {
        Codec::Avc => Some(mp4::VisualCodec::Avc),
        Codec::Hevc => Some(mp4::VisualCodec::Hevc),
        Codec::Av1 => Some(mp4::VisualCodec::Av1),
        Codec::Vp9 => None,
    };
    spec.sample_entry = if let Some(codec) = visual {
        ensure!(
            !enc.config.is_empty(),
            "missing encoded video configuration"
        );
        mp4::SampleEntrySpec::Visual {
            codec,
            config: enc.config.clone(),
            width: enc.width,
            height: enc.height,
        }
    } else {
        // The VP9 software encoder emits profile 0, 8-bit 4:2:0 frames.
        // Leave the level unspecified instead of claiming an unverified one.
        use mp4_atom::{Encode, Pasp, Visual, Vp09, VpcC};
        let colour = spec.colour.unwrap_or_default();
        let entry = Vp09 {
            visual: Visual {
                width: enc.width,
                height: enc.height,
                data_reference_index: 1,
                ..Default::default()
            },
            vpcc: VpcC {
                profile: 0,
                level: 0,
                bit_depth: 8,
                chroma_subsampling: 1,
                video_full_range_flag: colour.full_range.unwrap_or(false),
                color_primaries: colour.primaries.unwrap_or(2),
                transfer_characteristics: colour.transfer.unwrap_or(2),
                matrix_coefficients: colour.matrix.unwrap_or(2),
                codec_initialization_data: Vec::new(),
            },
            pasp: spec.pixel_aspect.map(|p| Pasp {
                h_spacing: p.h_spacing,
                v_spacing: p.v_spacing,
            }),
            ..Default::default()
        };
        let mut data = Vec::new();
        entry.encode(&mut data)?;
        mp4::SampleEntrySpec::Raw(data)
    };
    let first = schedule[0].pts;
    if first != 0 {
        let last = schedule.last().context("missing video")?;
        let span = last.pts + u64::from(last.duration) - first;
        let to_movie = |n: u64| (n * u64::from(scale) + u64::from(CLOCK / 2)) / u64::from(CLOCK);
        spec.edit_list = EditList {
            movie_timescale: scale,
            entries: vec![
                EditEntry {
                    segment_duration: to_movie(first),
                    media_time: -1,
                    media_rate: 65536,
                },
                EditEntry {
                    segment_duration: to_movie(span),
                    media_time: 0,
                    media_rate: 65536,
                },
            ],
        };
    }
    Ok(spec)
}

fn mkv_video(
    track: &Track,
    enc: &VideoEncoder,
    scale: u64,
    tone_map: bool,
) -> Result<mkv::TrackSpec> {
    let mut spec = mkv::TrackSpec::copy_from(track)?;
    spec.timebase = Timebase::from_nanoseconds(u32::try_from(scale)?);
    let meta = &mut spec.matroska;
    meta.codec_id = enc.codec.mkv_name().into();
    meta.codec_name = None;
    meta.codec_private = (!enc.config.is_empty()).then(|| enc.config.clone());
    meta.default_duration = None;
    meta.codec_delay = 0;
    meta.seek_pre_roll = 0;
    meta.lacing = false;
    if tone_map {
        let video = meta.video.as_mut().context("missing output video")?;
        // Raw Matroska Colour can also contain mastering metadata, bit
        // depth and MaxCLL that no longer describe the encoded SDR stream.
        video.extra.retain(|e| e.id != 0x55b0);
        video.colour = Some(super::tone::SDR);
    }
    Ok(spec)
}

impl<'a> Sink<'a> {
    pub(super) fn open(
        source: &mut Input,
        dest: &'a mut File,
        options: &Options,
        encode: Option<(&VideoEncoder, &[Stamp], u32)>,
    ) -> Result<Self> {
        // Use microsecond output ticks, or a finer exact divisor for unusual
        // source clocks. Changing TimestampScale must never discard input ticks.
        let mut scale = crate::clock::MKV_TICK_NS;
        if let Input::Mkv(src) = source {
            let mut tick = src.info().timestamp_scale;
            ensure!(
                (1..=1_000_000_000).contains(&tick),
                "invalid Matroska clock"
            );
            while tick != 0 {
                (scale, tick) = (tick, scale % tick);
            }
        }
        let mut writer = if options.mkv {
            let mut opts = mkv::MkvOptions {
                timestamp_scale: scale,
                ..Default::default()
            };
            if let Input::Mkv(src) = source {
                opts.title = src.info().title.clone();
            }
            let mut mux = mkv::Muxer::new(dest, opts)?;
            match source {
                Input::Mp4(src) => {
                    mux.set_metadata(mkv::tags_from_mp4(src.metadata())?)?;
                    mux.set_chapters(src.chapters().to_vec())?;
                }
                Input::Mkv(src) => {
                    mux.set_metadata(src.metadata().to_vec())?;
                    mux.set_chapters(src.chapters().to_vec())?;
                    let mut remaining = 64u64 * 1024 * 1024;
                    for item in src.attachments().to_vec() {
                        remaining = remaining
                            .checked_sub(item.size)
                            .context("oversized attachments")?;
                        let bytes = src.read_attachment(&item)?;
                        mux.attach(&mkv::AttachmentIn {
                            uid: Some(item.uid),
                            name: &item.name,
                            mime: &item.mime,
                            description: item.description.as_deref(),
                            data: &bytes,
                        })?;
                    }
                }
            }
            Writer::Mkv(Box::new(mux), None, scale)
        } else {
            let mut mux = mp4::Muxer::new(
                dest,
                mp4::MuxOptions {
                    faststart: true,
                    movie_timescale: CLOCK,
                    ..Default::default()
                },
            )?;
            let (metadata, chapters) = match source {
                Input::Mp4(src) => (src.metadata(), src.chapters()),
                Input::Mkv(src) => {
                    ensure!(
                        src.attachments().is_empty(),
                        "MP4 cannot preserve Matroska attachments"
                    );
                    (src.metadata(), src.chapters())
                }
            };
            mux.set_metadata(metadata.to_vec())?;
            mux.set_chapters(mp4::StreamCopy::chapters(chapters))?;
            Writer::Mp4(Box::new(mux), None)
        };
        let mut copy = Vec::new();
        let mut budget = 4_000_000usize;
        for (index, t) in source.tracks().iter().enumerate() {
            if !options.includes(index) || t.chapter_track {
                continue;
            }
            if let Some((enc, schedule, _)) = encode.filter(|(_, _, id)| *id == t.id) {
                match &mut writer {
                    Writer::Mp4(mux, id) => {
                        *id = Some(mux.add_track(mp4_video(
                            t,
                            enc,
                            schedule,
                            CLOCK,
                            options.tone_map,
                        )?)?)
                    }
                    Writer::Mkv(mux, id, _) => {
                        *id = Some(mux.add_track(mkv_video(t, enc, scale, options.tone_map)?)?)
                    }
                }
                continue;
            }
            budget = budget
                .checked_sub(t.sample_count as usize)
                .context("too many copied samples")?;
            ensure!(t.sample_count > 0, "empty track");
            let mut packets = source.packets(t.id)?.collect::<Result<Vec<_>, _>>()?;
            ensure!(
                packets.len() == t.sample_count as usize,
                "missing copied samples"
            );
            let plan = match &mut writer {
                Writer::Mp4(mux, _) => {
                    let plan = mp4::StreamCopy::plan(t, &packets, CLOCK)?;
                    CopyPlan::Mp4(mux.add_track(plan.spec.clone())?, Box::new(plan))
                }
                Writer::Mkv(mux, _, _) => {
                    let plan = if t.matroska.is_some() {
                        mkv::StreamCopy::plan(t, &packets)?
                    } else {
                        crate::publish::matroska_plan(t, &mut packets, scale)?
                    };
                    CopyPlan::Mkv(mux.add_track(plan.spec.clone())?, Box::new(plan))
                }
            };
            copy.push(CopyTrack {
                id: t.id,
                timebase: t.timebase,
                packets: source.packets(t.id)?.peekable(),
                plan,
            });
        }
        let first = encode.map_or(0, |(_, schedule, _)| schedule[0].pts);
        Ok(Self {
            writer,
            copy,
            first,
        })
    }

    pub(super) fn video(&mut self, unit: &Unit, stamp: Stamp) -> Result<()> {
        match &mut self.writer {
            Writer::Mp4(mux, Some(id)) => {
                let pts = i64::try_from(stamp.pts - self.first)?;
                mux.write_packet(
                    *id,
                    &mp4::PacketIn {
                        data: &unit.data,
                        pts,
                        dts: pts,
                        duration: Some(u64::from(stamp.duration)),
                        sync: unit.sync,
                    },
                )?;
            }
            Writer::Mkv(mux, Some(id), scale) => {
                let to_tick = |v: u64| {
                    let d = u128::from(*scale) * u128::from(CLOCK);
                    ((u128::from(v) * 1_000_000_000 + d / 2) / d) as u64
                };
                let pts = to_tick(stamp.pts);
                let duration = to_tick(stamp.pts + u64::from(stamp.duration)) - pts;
                ensure!(duration > 0, "output clock too coarse");
                mux.write_packet(
                    *id,
                    &mkv::PacketIn {
                        data: &unit.data,
                        pts: i64::try_from(pts)?,
                        duration: Some(duration),
                        sync: unit.sync,
                        discardable: false,
                        discard_padding: None,
                    },
                )?;
            }
            _ => bail!("missing video output"),
        }
        Ok(())
    }

    pub(super) fn copy_until(
        &mut self,
        source: &mut Input,
        until: u64,
        cancel: &impl Fn() -> bool,
    ) -> Result<u64> {
        let mut copied = 0;
        loop {
            let mut next = None;
            for (index, track) in self.copy.iter_mut().enumerate() {
                let Some(packet) = track.packets.peek() else {
                    continue;
                };
                let p = packet
                    .as_ref()
                    .map_err(|e| anyhow::anyhow!("input packet: {e}"))?;
                let at = i128::from(p.dts.unwrap_or(p.pts))
                    * i128::from(track.timebase.num)
                    * i128::from(CLOCK)
                    / i128::from(track.timebase.den);
                if at <= i128::from(until) && next.is_none_or(|(_, old)| at < old) {
                    next = Some((index, at));
                }
            }
            let Some((i, _)) = next else { break };
            ensure!(!cancel(), "packet copy cancelled");
            let track = &mut self.copy[i];
            let p: Packet = track.packets.next().context("sample disappeared")??;
            ensure!(p.track_id == track.id, "unexpected packet track");
            let bytes = source.read(&p)?;
            match (&mut self.writer, &track.plan) {
                (Writer::Mkv(mux, ..), CopyPlan::Mkv(id, plan)) => {
                    if let Some(block) = plan.packet(&p, &bytes)? {
                        mux.write_packet(*id, &block)?;
                    }
                }
                (Writer::Mp4(mux, ..), CopyPlan::Mp4(id, plan)) => {
                    mux.write_packet(*id, &plan.packet(&p, &bytes)?)?
                }
                _ => bail!("stream copy target changed"),
            }
            copied += 1;
        }
        Ok(copied)
    }

    pub(super) fn finish(self) -> Result<()> {
        match self.writer {
            Writer::Mkv(mux, ..) => {
                mux.finish()?;
            }
            Writer::Mp4(mux, ..) => {
                mux.finish()?;
            }
        }
        Ok(())
    }
}
