//! Software video encoders. Output is in presentation order, with no B-frame
//! delay, and MP4/Matroska-compatible length prefixes for AVC and HEVC.
mod avc;
mod core;

use crate::video::Picture;
use anyhow::{bail, ensure, Context, Result};
use oxideav_core::{
    CodecId, CodecParameters, Encoder, ExecutionContext, Frame, PixelFormat, Rational, VideoFrame,
    VideoPlane,
};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Codec {
    Avc,
    Hevc,
    Av1,
    Vp9,
}

impl Codec {
    pub(crate) fn parse(codec: &str) -> Result<Self> {
        match codec {
            "h264" | "avc" | "libx264" => Ok(Self::Avc),
            "hevc" | "h265" | "libx265" => Ok(Self::Hevc),
            "av1" | "libsvtav1" => Ok(Self::Av1),
            "vp9" | "libvpx-vp9" => Ok(Self::Vp9),
            _ => bail!("unsupported native video codec"),
        }
    }

    pub(crate) fn mkv_name(self) -> &'static str {
        match self {
            Self::Avc => "V_MPEG4/ISO/AVC",
            Self::Hevc => "V_MPEGH/ISO/HEVC",
            Self::Av1 => "V_AV1",
            Self::Vp9 => "V_VP9",
        }
    }
}

pub(crate) struct Unit {
    pub data: Vec<u8>,
    pub sync: bool,
}

enum Backend {
    FastAvc(Box<avc::FastAvcEncoder>),
    Oxide(Box<dyn Encoder>, Option<[Vec<u8>; 3]>),
    Vp9(Box<rusty_vp9::Vp9Encoder>),
    Av1(Box<rav1e::Context<u8>>),
}

pub(crate) struct VideoEncoder {
    backend: Backend,
    pub codec: Codec,
    pub width: u16,
    pub height: u16,
    pub config: Vec<u8>,
    pub gop: u32,
    sent: u64,
    emitted: u64,
}

pub(crate) struct Settings<'a> {
    pub codec: Codec,
    pub fps: (u32, u32),
    pub quality: Option<u8>,
    pub preset: Option<&'a str>,
    pub bitrate: Option<u32>,
}

impl VideoEncoder {
    pub fn new(width: u16, height: u16, settings: Settings<'_>) -> Result<Self> {
        let Settings {
            codec,
            fps: (num, den),
            quality,
            preset,
            bitrate,
        } = settings;
        ensure!(
            width >= 16 && height >= 16 && width.is_multiple_of(2) && height.is_multiple_of(2),
            "expected even video dimensions"
        );
        ensure!(
            num > 0 && den > 0 && num <= den.saturating_mul(240),
            "invalid video rate"
        );
        let gop = ((f64::from(num) / f64::from(den) * 2.).round() as u32).clamp(1, 480);
        let speed = match preset {
            Some("ultrafast" | "superfast" | "veryfast") => 0,
            Some("faster" | "fast" | "medium") | None => 1,
            Some("slow" | "slower" | "veryslow") => 2,
            _ => bail!("unsupported native preset"),
        };
        let threads = core::threads::thread_budget();
        let mut config = Vec::new();
        let backend = match codec {
            Codec::Avc => {
                ensure!(
                    quality.is_none_or(|q| (1..=51).contains(&q)),
                    "unsupported video quality"
                );
                let rc = if let Some(bps) = bitrate {
                    ensure!(
                        (32_000..=200_000_000).contains(&bps),
                        "invalid playback bitrate"
                    );
                    core::rc::RcMode::Vbr {
                        target_bps: bps,
                        fps_num: num,
                        fps_den: den,
                    }
                } else {
                    core::rc::RcMode::Crf(quality.unwrap_or(23))
                };
                let enc = Box::new(avc::FastAvcEncoder::new(avc::AvcConfig {
                    width: usize::from(width),
                    height: usize::from(height),
                    fps_num: num,
                    fps_den: den,
                    gop,
                    speed: speed as u8,
                    use_cabac: true,
                    rc,
                }));
                config = enc.avcc().to_vec();
                Backend::FastAvc(enc)
            }
            Codec::Hevc => {
                let mut p = CodecParameters::video(CodecId::new("hevc"));
                p.width = Some(u32::from(width));
                p.height = Some(u32::from(height));
                p.pixel_format = Some(PixelFormat::Yuv420P);
                p.frame_rate = Some(Rational::new(i64::from(num), i64::from(den)));
                p.options.insert("gop", gop.to_string());
                ensure!(
                    quality.is_none_or(|q| (1..=51).contains(&q)),
                    "unsupported video quality"
                );
                p.options.insert("mode", "inter");
                p.options.insert("qp", quality.unwrap_or(26).to_string());
                p.options.insert("fps", format!("{num}/{den}"));
                if speed > 0 {
                    p.options.insert("deblock", "true");
                }
                if speed > 1 {
                    p.options.insert("sao", "true");
                }
                let mut enc = oxideav_h265::make_encoder(&p)?;
                enc.set_execution_context(&ExecutionContext::with_threads(threads));
                config = enc.output_params().extradata.clone();
                Backend::Oxide(enc, None)
            }
            Codec::Vp9 => {
                ensure!(
                    quality.is_none_or(|q| (1..=63).contains(&q)),
                    "unsupported VP9 quality"
                );
                let mut enc = Box::new(rusty_vp9::Vp9Encoder::default());
                enc.configure(&rusty_vp9::Vp9EncoderConfig {
                    crf: Some(u32::from(quality.unwrap_or(31))),
                    speed: Some([8, 5, 2][speed]),
                    keyframe_interval: Some(gop),
                    fps: Some(f64::from(num) / f64::from(den)),
                    lag: Some(0),
                    ..Default::default()
                })?;
                Backend::Vp9(enc)
            }
            Codec::Av1 => {
                ensure!(quality.is_none_or(|q| q <= 63), "unsupported AV1 quality");
                let mut params = rav1e::EncoderConfig::with_speed_preset([10, 8, 6][speed]);
                params.width = usize::from(width);
                params.height = usize::from(height);
                params.time_base = rav1e::prelude::Rational::new(u64::from(den), u64::from(num));
                params.low_latency = true;
                params.min_key_frame_interval = 1;
                params.max_key_frame_interval = u64::from(gop);
                params.quantizer = usize::from(quality.unwrap_or(30)) * 4;
                let enc = rav1e::Config::new()
                    .with_threads(threads)
                    .with_encoder_config(params)
                    .new_context::<u8>()?;
                config = enc.container_sequence_header();
                Backend::Av1(Box::new(enc))
            }
        };
        Ok(Self {
            backend,
            codec,
            width,
            height,
            config,
            gop,
            sent: 0,
            emitted: 0,
        })
    }

    pub fn push(&mut self, picture: Option<Picture>) -> Result<Vec<Unit>> {
        let finish = picture.is_none();
        let mut out = Vec::new();
        if let Some(pic) = &picture {
            pic.validate()?;
            ensure!(
                pic.depth == 8
                    && pic.width == u32::from(self.width)
                    && pic.height == u32::from(self.height),
                "encoder requires constant 8-bit 4:2:0 video"
            );
            self.sent += 1;
        }
        let w = usize::from(self.width);
        match &mut self.backend {
            Backend::FastAvc(enc) => {
                if let Some(pic) = &picture {
                    let (data, sync) = enc.encode_frame(&pic.planes);
                    out.push(Unit { data, sync });
                }
            }
            Backend::Oxide(enc, header_cache) => {
                if let Some(pic) = picture {
                    let planes = pic
                        .planes
                        .into_iter()
                        .zip([w, w / 2, w / 2])
                        .map(|(data, stride)| VideoPlane { data, stride })
                        .collect();
                    enc.send_frame(&Frame::Video(VideoFrame {
                        pts: Some(self.sent as i64 - 1),
                        planes,
                    }))?;
                } else {
                    enc.flush()?;
                }
                loop {
                    let p = match enc.receive_packet() {
                        Ok(p) => p,
                        Err(oxideav_core::Error::NeedMore | oxideav_core::Error::Eof) => break,
                        Err(e) => return Err(e.into()),
                    };
                    let sync = p.is_keyframe();
                    let data = if self.codec == Codec::Hevc {
                        hevc_sample(&p.data, &mut self.config, header_cache)?
                    } else {
                        p.data
                    };
                    out.push(Unit { data, sync });
                }
            }
            Backend::Vp9(enc) => {
                if let Some(pic) = picture {
                    let [y, u, v] = &pic.planes;
                    enc.push_frame([y, u, v], [w, w / 2, w / 2], pic.width, pic.height)?;
                } else {
                    enc.flush();
                }
                loop {
                    match enc.next_packet() {
                        Ok(p) => out.push(Unit {
                            data: p.data,
                            sync: p.keyframe,
                        }),
                        Err(rusty_vp9::Error::Again | rusty_vp9::Error::Eof) => break,
                        Err(e) => return Err(e.into()),
                    }
                }
            }
            Backend::Av1(enc) => {
                if let Some(pic) = picture {
                    let mut frame = enc.new_frame();
                    for ((plane, raw), stride) in
                        frame
                            .planes
                            .iter_mut()
                            .zip(pic.planes)
                            .zip([w, w / 2, w / 2])
                    {
                        plane.copy_from_raw_u8(&raw, stride, 1);
                    }
                    enc.send_frame(frame)?;
                } else {
                    enc.flush();
                }
                loop {
                    match enc.receive_packet() {
                        Ok(p) => {
                            ensure!(
                                p.input_frameno == self.emitted + out.len() as u64,
                                "AV1 encoder changed display order"
                            );
                            out.push(Unit {
                                data: p.data,
                                sync: p.frame_type == rav1e::prelude::FrameType::KEY,
                            });
                        }
                        Err(rav1e::EncoderStatus::Encoded) => continue,
                        Err(
                            rav1e::EncoderStatus::NeedMoreData | rav1e::EncoderStatus::LimitReached,
                        ) => break,
                        Err(e) => return Err(e.into()),
                    }
                }
            }
        }
        for u in &out {
            ensure!(
                !u.data.is_empty() && u.data.len() <= 16 * 1024 * 1024,
                "bad encoded picture size"
            );
            ensure!(self.emitted != 0 || u.sync, "expected an initial key frame");
            self.emitted += 1;
        }
        ensure!(
            self.emitted <= self.sent && (!finish || self.emitted == self.sent),
            "encoder dropped or added pictures"
        );
        Ok(out)
    }
}

/// Convert the encoder's Annex B access unit to hvc1 and retain the actual
/// VPS/SPS/PPS in hvcC. Repeated headers are verified by byte equality
/// against the cached raw NALs without re-parsing the SPS.
fn hevc_sample(
    bytes: &[u8],
    config: &mut Vec<u8>,
    header_cache: &mut Option<[Vec<u8>; 3]>,
) -> Result<Vec<u8>> {
    let mut result = Vec::with_capacity(bytes.len());
    let mut headers: [Option<&[u8]>; 3] = [None; 3];
    let (_, mut pos) =
        core::bits::find_annexb_start_code(bytes, 0).context("HEVC start code missing")?;
    while pos < bytes.len() {
        let next = core::bits::find_annexb_start_code(bytes, pos);
        let end = next.map_or(bytes.len(), |(sc_start, _)| sc_start);
        let mut nal = &bytes[pos..end];
        while let Some((&0, rest)) = nal.split_last() {
            nal = rest;
        }
        ensure!(nal.len() >= 2, "empty HEVC NAL");
        let kind = (nal[0] >> 1) & 63;
        if (32..=34).contains(&kind) {
            headers[usize::from(kind) - 32] = Some(nal);
        } else {
            result.extend_from_slice(&u32::try_from(nal.len())?.to_be_bytes());
            result.extend_from_slice(nal);
        }
        match next {
            Some((_, next_pos)) => pos = next_pos,
            None => break,
        }
    }
    if headers.iter().any(Option::is_some) {
        let vps = headers[0].context("incomplete HEVC parameter sets")?;
        let sps_nal = headers[1].context("missing HEVC SPS")?;
        let pps = headers[2].context("incomplete HEVC parameter sets")?;
        if let Some(cached) = header_cache {
            ensure!(
                cached[0] == vps && cached[1] == sps_nal && cached[2] == pps,
                "HEVC parameter sets changed"
            );
        } else {
            let sps = rust_h265::parse_nal(sps_nal).context("invalid HEVC SPS")?;
            let bits = sps.rbsp.get(..13).context("short HEVC profile")?;
            let mut rec = Vec::with_capacity(23 + 3 * 5 + vps.len() + sps_nal.len() + pps.len());
            rec.push(1);
            // general_profile_tier_level, spatial segmentation unspecified,
            // parallelism unspecified, 4:2:0, 8-bit, variable frame rate.
            rec.extend_from_slice(&bits[1..13]);
            rec.extend_from_slice(&[0xf0, 0, 0xfc, 0xfd, 0xf8, 0xf8, 0, 0]);
            let layers = ((bits[0] >> 1) & 7) + 1;
            rec.push((layers << 3) | ((bits[0] & 1) << 2) | 3);
            rec.push(3);
            for (index, nal) in [vps, sps_nal, pps].into_iter().enumerate() {
                rec.extend_from_slice(&[0x80 | (32 + index as u8), 0, 1]);
                rec.extend_from_slice(&u16::try_from(nal.len())?.to_be_bytes());
                rec.extend_from_slice(nal);
            }
            ensure!(
                config.is_empty() || *config == rec,
                "HEVC parameter sets changed"
            );
            *config = rec;
            *header_cache = Some([vps.to_vec(), sps_nal.to_vec(), pps.to_vec()]);
        }
    }
    ensure!(!config.is_empty(), "HEVC key frame has no configuration");
    Ok(result)
}
